//! GitDeck 核心微基准测试（零外部依赖，支持基线保存与对比）。
//!
//! 用法：
//!   cargo bench --bench core_bench
//!   cargo bench --bench core_bench -- --quick
//!   cargo bench --bench core_bench -- --save-baseline target/bench-baseline.json
//!   cargo bench --bench core_bench -- --compare target/bench-baseline.json

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::hint::black_box;
use std::time::{Duration, Instant};

use gitdeck_core::{
    HighlightSession, SpanEncoding, WhitespaceMode, diff_texts, git::log::parse_log,
    git::status::parse_status_v2, graph, highlight, highlight_with_encoding, line_changes,
    partial_text,
};

struct BenchConfig {
    quick: bool,
    save_baseline: Option<String>,
    compare: Option<String>,
}

fn parse_args() -> BenchConfig {
    let mut args = env::args().skip(1);
    let mut cfg = BenchConfig {
        quick: false,
        save_baseline: None,
        compare: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--quick" => cfg.quick = true,
            "--save-baseline" => cfg.save_baseline = args.next(),
            "--compare" => cfg.compare = args.next(),
            "--bench" => {}
            _ => {}
        }
    }
    cfg
}

fn run_bench<F: FnMut()>(name: &str, iters: usize, mut f: F) -> (String, f64) {
    // 预热
    f();
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let median = samples[samples.len() / 2];
    let mean_ns: u128 =
        samples.iter().map(Duration::as_nanos).sum::<u128>() / (samples.len() as u128);
    let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)];
    let median_us = median.as_secs_f64() * 1_000_000.0;
    let mean_us = (mean_ns as f64) / 1_000.0;
    let p95_us = p95.as_secs_f64() * 1_000_000.0;
    println!(
        "{name:<34} median: {median_us:>10.1} us | mean: {mean_us:>10.1} us | p95: {p95_us:>10.1} us ({iters} iters)"
    );
    (name.to_owned(), median_us)
}

fn gen_status_v2(count: usize) -> Vec<u8> {
    let mut out = String::with_capacity(count * 96);
    out.push_str("# branch.oid 0123456789abcdef0123456789abcdef01234567\0");
    out.push_str("# branch.head main\0");
    out.push_str("# branch.upstream origin/main\0");
    out.push_str("# branch.ab +3 -1\0");
    for i in 0..count {
        match i % 5 {
            0 => out.push_str(&format!(
                "1 .M N... 100644 100644 100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb src/module_{}/file_{i}.rs\0",
                i % 50
            )),
            1 => out.push_str(&format!(
                "1 M. N... 100644 100644 100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb src/module_{}/staged_{i}.rs\0",
                i % 50
            )),
            2 => out.push_str(&format!(
                "2 R. N... 100644 100644 100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa R100 src/new_{i}.rs\0src/old_{i}.rs\0"
            )),
            _ => out.push_str(&format!("? untracked/dir_{}/item_{i}.txt\0", i % 100)),
        }
    }
    out.into_bytes()
}

fn gen_log_output(count: usize) -> Vec<u8> {
    let mut out = String::with_capacity(count * 160);
    for i in 0..count {
        let hash = format!("{i:040x}");
        let parent = if i + 1 < count {
            format!("{:040x}", i + 1)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "{hash}\x1f{parent}\x1fAlice Dev\x1falice@example.com\x1f1700000000\x1fAlice Dev\x1falice@example.com\x1f1700000000\x1ffeat(core): implement change #{i}\x1e\n"
        ));
    }
    out.into_bytes()
}

fn gen_linear_commits(count: usize) -> Vec<(String, Vec<String>)> {
    (0..count)
        .map(|i| {
            let hash = format!("{i:040x}");
            let mut parents = Vec::new();
            if i + 1 < count {
                parents.push(format!("{:040x}", i + 1));
            }
            if i % 20 == 0 && i + 5 < count {
                parents.push(format!("{:040x}", i + 5));
            }
            (hash, parents)
        })
        .collect()
}

/// 生成多分支高并发拓扑：`lanes` 条分支并行推进，定期合并与分叉。
fn gen_wide_commits(count: usize, lanes: usize) -> Vec<(String, Vec<String>)> {
    let mut commits = Vec::with_capacity(count);
    for i in 0..count {
        let hash = format!("{i:040x}");
        let mut parents = Vec::new();
        if i + lanes < count {
            parents.push(format!("{:040x}", i + lanes));
        }
        // 每隔一定步数引入跨泳道合并，模拟真实多分支仓库。
        if i % 7 == 0 && i + lanes + 1 < count {
            parents.push(format!("{:040x}", i + lanes + 1));
        }
        commits.push((hash, parents));
    }
    commits
}

fn gen_rust_source(approx_bytes: usize) -> String {
    let block = r#"/// 计算并返回规范化后的配置项列表。
pub fn process_items(items: &[&str], limit: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(limit.min(items.len()));
    for (idx, item) in items.iter().enumerate() {
        if idx >= limit {
            break;
        }
        let trimmed = item.trim();
        if !trimmed.is_empty() && !trimmed.starts_with("//") {
            out.push(format!("{idx}: {trimmed} // 中文注释"));
        }
    }
    out
}

"#;
    let repeats = (approx_bytes / block.len()).max(1);
    block.repeat(repeats)
}

fn gen_diff_pair(lines: usize) -> (String, String) {
    let mut old = String::with_capacity(lines * 48);
    let mut new = String::with_capacity(lines * 48);
    for i in 0..lines {
        let line = format!("    let value_{i} = compute_metric(input_{i}, {i});\n");
        old.push_str(&line);
        if i % 20 == 0 {
            new.push_str(&format!(
                "    let value_{i} = compute_metric_v2(input_{i}, {}, true);\n",
                i + 1
            ));
        } else if i % 53 == 0 {
            // 删除此行
        } else {
            new.push_str(&line);
            if i % 41 == 0 {
                new.push_str(&format!("    log_metric(value_{i});\n"));
            }
        }
    }
    (old, new)
}

fn main() {
    let cfg = parse_args();
    let scale = if cfg.quick { 1 } else { 5 };

    println!("=== GitDeck Core Benchmarks (quick={}) ===", cfg.quick);

    let status_bytes = gen_status_v2(10_000);
    let log_bytes = gen_log_output(20_000);
    let linear_commits = gen_linear_commits(20_000);
    let wide_commits = gen_wide_commits(5_000, 100);
    let rust_10k = gen_rust_source(10 * 1024);
    let rust_500k = gen_rust_source(500 * 1024);
    let (diff_old, diff_new) = gen_diff_pair(5_000);

    let mut results = BTreeMap::new();
    let mut record = |(k, v): (String, f64)| {
        results.insert(k, v);
    };

    record(run_bench("parse_status_v2_10k", 3 * scale, || {
        black_box(parse_status_v2(black_box(&status_bytes)).unwrap());
    }));
    record(run_bench("parse_log_20k", 3 * scale, || {
        black_box(parse_log(black_box(&log_bytes)).unwrap());
    }));
    record(run_bench("graph_layout_20k_linear", 3 * scale, || {
        black_box(graph::layout(black_box(&linear_commits)));
    }));
    record(run_bench("graph_layout_5k_100_lanes", 2 * scale, || {
        black_box(graph::layout(black_box(&wide_commits)));
    }));
    record(run_bench("highlight_rust_10kb", 4 * scale, || {
        black_box(highlight("rust".into(), rust_10k.clone()));
    }));
    record(run_bench("highlight_rust_500kb", scale, || {
        black_box(highlight("rust".into(), rust_500k.clone()));
    }));
    record(run_bench("highlight_rust_500kb_utf8", scale, || {
        black_box(highlight_with_encoding(
            "rust".into(),
            rust_500k.clone(),
            SpanEncoding::Utf8Bytes,
        ));
    }));
    {
        let session =
            HighlightSession::new("rust".into(), rust_500k.clone(), SpanEncoding::Utf8Bytes);
        let edit_pos = rust_500k.find("limit").unwrap() as u32;
        let mut toggle = false;
        record(run_bench("highlight_500kb_inc_viewport", 4 * scale, || {
            let (old_len, repl) = if toggle { (6, "limit") } else { (5, "limit1") };
            toggle = !toggle;
            let _dirty = session.apply_edit(edit_pos, edit_pos + old_len, repl.into());
            // 查询当前视口（约 4 KB，对应 100 行可见代码）
            let end = (edit_pos + 4096).min(rust_500k.len() as u32);
            black_box(session.highlight_range(edit_pos.saturating_sub(512), end));
        }));
    }
    record(run_bench("line_changes_5k_lines", 3 * scale, || {
        black_box(line_changes(diff_old.clone(), diff_new.clone()));
    }));
    record(run_bench("diff_texts_5k_lines", 2 * scale, || {
        black_box(diff_texts(
            diff_old.clone(),
            diff_new.clone(),
            WhitespaceMode::Compare,
        ));
    }));
    record(run_bench("partial_text_5k_lines", 3 * scale, || {
        black_box(partial_text(
            diff_old.clone(),
            diff_new.clone(),
            vec![0, 20, 40, 60],
            vec![53, 106],
        ));
    }));

    if let Some(path) = &cfg.save_baseline {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(&results).expect("serialize baseline");
        fs::write(path, json).expect("write baseline");
        println!("Saved baseline to {path}");
    }

    if let Some(path) = &cfg.compare {
        let text = fs::read_to_string(path).expect("read baseline");
        let base: BTreeMap<String, f64> = serde_json::from_str(&text).expect("parse baseline");
        println!("\n=== Comparison vs {path} ===");
        for (name, current) in &results {
            if let Some(prev) = base.get(name) {
                let pct = ((*current - *prev) / *prev) * 100.0;
                let speedup = *prev / *current;
                println!(
                    "{name:<34} {prev:>10.1} us -> {current:>10.1} us ({pct:+6.1}%, {speedup:.2}x)"
                );
            }
        }
    }
}
