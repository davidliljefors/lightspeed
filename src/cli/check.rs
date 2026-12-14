//! `check`: run Phase 1 & Phase 2 diagnostics across every translation unit in a compile database.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use lightspeed::base::source::LineIndex;
use lightspeed::diagnostics::{Diagnostic, DiagnosticCode, DiagnosticsMode, FileDiagContext, analyze_file, analyze_semantic};
use lightspeed::parser::{ParseOutput, parse};
use lightspeed::pp::vfs::DiskFs;
use lightspeed::pp::{PpConfig, PpOutput, Preprocessor, SharedHeaders};
use lightspeed::query::{DiskText, Query};
use lightspeed::symbols::SymbolDb;
use lightspeed::workspace::index::Index;
use lightspeed::SourceFile;
use rayon::prelude::*;

struct Example {
    file: String,
    line: u32,
    col: u32,
    code: DiagnosticCode,
    message: String,
}

fn usage() {
    eprintln!(
        "usage: lightspeed check <compile_commands.json|.bin> [--mode syntax|semantic|all] [--limit N] [--sample N] [--jobs N] [--fail-on-error]"
    );
}

pub(super) fn check_cmd(default_threads: usize, args: &[String]) -> i32 {
    let mut cdb_path: Option<String> = None;
    let mut mode = DiagnosticsMode::All;
    let mut limit: Option<usize> = None;
    let mut sample: usize = 20;
    let mut jobs: usize = default_threads;
    let mut fail_on_error = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--mode=") {
            match DiagnosticsMode::parse(v) {
                Some(m) if m.is_enabled() => mode = m,
                _ => {
                    eprintln!("lightspeed check: invalid --mode '{v}' (expected syntax, semantic, or all)");
                    return 2;
                }
            }
        } else if a == "--mode" {
            let Some(v) = args.get(i + 1) else {
                eprintln!("lightspeed check: --mode requires a value");
                return 2;
            };
            match DiagnosticsMode::parse(v) {
                Some(m) if m.is_enabled() => mode = m,
                _ => {
                    eprintln!("lightspeed check: invalid --mode '{v}' (expected syntax, semantic, or all)");
                    return 2;
                }
            }
            i += 1;
        } else if let Some(v) = a.strip_prefix("--limit=") {
            match v.parse::<usize>() {
                Ok(n) => limit = Some(n),
                Err(_) => {
                    eprintln!("lightspeed check: invalid --limit '{v}'");
                    return 2;
                }
            }
        } else if a == "--limit" {
            match args.get(i + 1).and_then(|v| v.parse::<usize>().ok()) {
                Some(n) => {
                    limit = Some(n);
                    i += 1;
                }
                None => {
                    eprintln!("lightspeed check: --limit requires a number");
                    return 2;
                }
            }
        } else if let Some(v) = a.strip_prefix("--sample=") {
            match v.parse::<usize>() {
                Ok(n) => sample = n,
                Err(_) => {
                    eprintln!("lightspeed check: invalid --sample '{v}'");
                    return 2;
                }
            }
        } else if a == "--sample" {
            match args.get(i + 1).and_then(|v| v.parse::<usize>().ok()) {
                Some(n) => {
                    sample = n;
                    i += 1;
                }
                None => {
                    eprintln!("lightspeed check: --sample requires a number");
                    return 2;
                }
            }
        } else if let Some(v) = a.strip_prefix("--jobs=") {
            match v.parse::<usize>() {
                Ok(n) if n > 0 => jobs = n,
                _ => {
                    eprintln!("lightspeed check: invalid --jobs '{v}'");
                    return 2;
                }
            }
        } else if a == "--jobs" {
            match args.get(i + 1).and_then(|v| v.parse::<usize>().ok()).filter(|&n| n > 0) {
                Some(n) => {
                    jobs = n;
                    i += 1;
                }
                None => {
                    eprintln!("lightspeed check: --jobs requires a positive number");
                    return 2;
                }
            }
        } else if a == "--fail-on-error" {
            fail_on_error = true;
        } else if a.starts_with('-') {
            eprintln!("lightspeed check: unknown flag '{a}'");
            usage();
            return 2;
        } else if cdb_path.is_none() {
            cdb_path = Some(a.clone());
        } else {
            eprintln!("lightspeed check: unexpected argument '{a}'");
            usage();
            return 2;
        }
        i += 1;
    }

    let Some(path) = cdb_path else {
        usage();
        return 2;
    };
    let mut db = match super::load_cdb(&path) {
        Some(db) => db,
        None => return 1,
    };
    db.add_system_includes();

    let pool = super::pool(jobs);
    let fs = DiskFs;
    let shared = Arc::new(SharedHeaders::default());
    let t0 = Instant::now();

    let (mut index, db_ref): (Option<Index>, Option<lightspeed::workspace::compile_commands::CompileDb>) = if mode.includes_semantic() {
        let idx = pool.install(|| Index::build(db, Default::default()));
        (Some(idx), None)
    } else {
        (None, Some(db))
    };
    let n_entries = {
        let cdb = match (&index, &db_ref) {
            (Some(idx), _) => &idx.cdb,
            (None, Some(db)) => db,
            (None, None) => unreachable!(),
        };
        match limit {
            Some(n) => n.min(cdb.entries.len()),
            None => cdb.entries.len(),
        }
    };

    // Per-TU result: (unreadable, diag_us, examples, missing_entered)
    let mut results: Vec<(bool, u64, Vec<Example>, Vec<String>)> = {
        let cdb = match (&index, &db_ref) {
            (Some(idx), _) => &idx.cdb,
            (None, Some(db)) => db,
            (None, None) => unreachable!(),
        };
        let entries = &cdb.entries[..n_entries];
        pool.install(|| {
            entries
                .par_iter()
                .map_init(
                    || {
                        let mut pp = Preprocessor::new(&fs, PpConfig::default());
                        pp.set_shared(Arc::clone(&shared));
                        (pp, PpOutput::default(), u64::MAX, ParseOutput::default())
                    },
                    |(pp, out, last, pres), e| {
                        if *last != e.flags_hash {
                            pp.set_flags(cdb.flags(e));
                            *last = e.flags_hash;
                        }
                        let Ok(src) = SourceFile::load(&e.file) else {
                            return (true, 0, Vec::new(), Vec::new());
                        };
                        let text = src.text();
                        pp.run(&e.file, text, out);
                        let mut shard = SymbolDb::new();
                        let file = shard.files.intern(&e.file);
                        parse(out, text, &mut shard, file, pres);

                        let td = Instant::now();
                        let data = analyze_file(
                            out,
                            pres,
                            text,
                            FileDiagContext {
                                is_exact_tu: true,
                                has_system_includes: cdb.flags(e).has_reliable_system_includes(),
                                profile: pp.effective_profile(),
                                mode,
                            },
                        );
                        let missing = if mode == DiagnosticsMode::All
                            && data.unresolved_includes == 0
                            && !data.has_structural_errors()
                            && let Some(idx) = index.as_ref()
                        {
                            idx.entered_headers_indexed(&data.entered_headers)
                        } else {
                            Vec::new()
                        };
                        let mut combined: Vec<Diagnostic> = if mode.includes_syntax() {
                            data.diagnostics.clone()
                        } else {
                            Vec::new()
                        };
                        if missing.is_empty()
                            && let Some(idx) = index.as_ref()
                            && mode.includes_semantic()
                        {
                            let q = Query::new(idx, &DiskText);
                            if let Some(sem) = analyze_semantic(&q, &e.file, text, &data, mode) {
                                combined.extend(sem);
                                combined.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)).then_with(|| a.code.cmp(&b.code)));
                                combined.dedup();
                            }
                        }
                        let diag_us = td.elapsed().as_micros() as u64;

                        let examples = if combined.is_empty() {
                            Vec::new()
                        } else {
                            let li = LineIndex::new(text);
                            combined
                                .into_iter()
                                .map(|d| {
                                    let (line, col) = li.line_col(d.start);
                                    Example {
                                        file: e.file.clone(),
                                        line: line as u32 + 1,
                                        col: col as u32 + 1,
                                        code: d.code,
                                        message: d.message,
                                    }
                                })
                                .collect()
                        };
                        (false, diag_us, examples, missing)
                    },
                )
                .collect()
        })
    };

    // Lazily index any entered headers that weren't reached during standalone header indexing,
    // then re-run semantic diagnostics on the affected TUs.
    if let Some(idx) = index.as_mut() {
        let mut retry: Vec<usize> = Vec::new();
        let mut any_indexed = false;
        for (entry_idx, (_, _, _, missing)) in results.iter_mut().enumerate() {
            if !missing.is_empty() {
                let paths = std::mem::take(missing);
                if idx.index_missing_headers(&paths, Some(entry_idx as u32)) {
                    any_indexed = true;
                }
                retry.push(entry_idx);
            }
        }
        if any_indexed {
            idx.flush();
        }
        if !retry.is_empty() {
            let idx_ref: &Index = idx;
            let cdb = &idx_ref.cdb;
            let retried: Vec<(usize, u64, Vec<Example>)> = pool.install(|| {
                retry
                    .par_iter()
                    .map_init(
                        || {
                            let mut pp = Preprocessor::new(&fs, PpConfig::default());
                            pp.set_shared(Arc::clone(&shared));
                            (pp, PpOutput::default(), u64::MAX, ParseOutput::default())
                        },
                        |(pp, out, last, pres), &entry_idx| {
                            let e = &cdb.entries[entry_idx];
                            if *last != e.flags_hash {
                                pp.set_flags(cdb.flags(e));
                                *last = e.flags_hash;
                            }
                            let Ok(src) = SourceFile::load(&e.file) else {
                                return (entry_idx, 0, Vec::new());
                            };
                            let text = src.text();
                            pp.run(&e.file, text, out);
                            let mut shard = SymbolDb::new();
                            let file = shard.files.intern(&e.file);
                            parse(out, text, &mut shard, file, pres);
                            let td = Instant::now();
                            let data = analyze_file(
                                out,
                                pres,
                                text,
                                FileDiagContext {
                                    is_exact_tu: true,
                                    has_system_includes: cdb.flags(e).has_reliable_system_includes(),
                                    profile: pp.effective_profile(),
                                    mode,
                                },
                            );
                            let mut combined: Vec<Diagnostic> = if mode.includes_syntax() {
                                data.diagnostics.clone()
                            } else {
                                Vec::new()
                            };
                            if mode.includes_semantic() {
                                let q = Query::new(idx_ref, &DiskText);
                                if let Some(sem) = analyze_semantic(&q, &e.file, text, &data, mode) {
                                    combined.extend(sem);
                                    combined.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)).then_with(|| a.code.cmp(&b.code)));
                                    combined.dedup();
                                }
                            }
                            let diag_us = td.elapsed().as_micros() as u64;
                            let examples = if combined.is_empty() {
                                Vec::new()
                            } else {
                                let li = LineIndex::new(text);
                                combined
                                    .into_iter()
                                    .map(|d| {
                                        let (line, col) = li.line_col(d.start);
                                        Example {
                                            file: e.file.clone(),
                                            line: line as u32 + 1,
                                            col: col as u32 + 1,
                                            code: d.code,
                                            message: d.message,
                                        }
                                    })
                                    .collect()
                            };
                            (entry_idx, diag_us, examples)
                        },
                    )
                    .collect()
            });
            for (entry_idx, diag_us, examples) in retried {
                results[entry_idx].1 = diag_us;
                results[entry_idx].2 = examples;
            }
        }
    }

    let wall_ms = t0.elapsed().as_secs_f64() * 1e3;
    let mut checked = 0usize;
    let mut unreadable = 0usize;
    let mut total_diags = 0usize;
    let mut by_code: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut latencies_us: Vec<u64> = Vec::with_capacity(n_entries);
    let mut samples: Vec<Example> = Vec::with_capacity(sample);

    for (failed, us, examples, _) in results {
        if failed {
            unreadable += 1;
            continue;
        }
        checked += 1;
        latencies_us.push(us);
        for ex in examples {
            total_diags += 1;
            *by_code.entry(ex.code.as_str()).or_insert(0) += 1;
            if samples.len() < sample {
                samples.push(ex);
            }
        }
    }

    latencies_us.sort_unstable();
    let pct = |p: f64| -> f64 {
        if latencies_us.is_empty() {
            return 0.0;
        }
        let idx = (((latencies_us.len() - 1) as f64) * p).round() as usize;
        latencies_us[idx.min(latencies_us.len() - 1)] as f64 / 1000.0
    };

    println!(
        "checked {checked} TUs ({unreadable} unreadable), mode={}, {total_diags} diagnostics | wall {wall_ms:.1} ms on {jobs} threads",
        mode.as_str()
    );
    if !by_code.is_empty() {
        println!("breakdown by code:");
        for (code, count) in &by_code {
            println!("  {code}: {count}");
        }
    }
    if !samples.is_empty() {
        println!("sample diagnostics (showing {}/{}):", samples.len(), total_diags);
        for ex in &samples {
            println!("  {}:{}:{} [{}] {}", ex.file, ex.line, ex.col, ex.code.as_str(), ex.message);
        }
    }
    println!("per-file diagnostic latency: p50 {:.3} ms, p95 {:.3} ms, p99 {:.3} ms", pct(0.50), pct(0.95), pct(0.99));

    if fail_on_error && total_diags > 0 { 1 } else { 0 }
}
