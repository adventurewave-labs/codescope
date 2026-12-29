//! CLI surface (ADR-0009). Verbs map 1:1 to query application services.

use crate::fresh::LiveGraph;
use crate::query::{self, QueryResult, DEFAULT_MAX_TOKENS};
use crate::{index, index_path, store::Store};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "codescope",
    version,
    about = "A blazing-fast code-intelligence engine for AI agents.",
    long_about = None
)]
pub struct Cli {
    /// Repository root to operate on.
    #[arg(long, short = 'p', global = true, default_value = ".")]
    pub path: PathBuf,

    /// Emit machine-readable JSON instead of human-readable text.
    #[arg(long, global = true)]
    pub json: bool,

    /// Token budget for query answers.
    #[arg(long, global = true, default_value_t = DEFAULT_MAX_TOKENS)]
    pub max_tokens: usize,

    /// Don't auto-refresh a stale index before answering a query.
    #[arg(long, global = true)]
    pub no_refresh: bool,

    /// Increase log verbosity (logs go to stderr only).
    #[arg(short = 'v', long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Build or incrementally refresh the index.
    Index,
    /// Who calls a symbol (transitively).
    Callers {
        symbol: String,
        #[arg(long, default_value_t = 3)]
        depth: u32,
    },
    /// What a symbol calls (transitively).
    Callees {
        symbol: String,
        #[arg(long, default_value_t = 3)]
        depth: u32,
    },
    /// What is downstream-affected if this symbol/file changes.
    #[command(name = "blast-radius")]
    BlastRadius { target: String },
    /// All references to a symbol.
    Refs { symbol: String },
    /// Where a symbol is defined.
    Def { symbol: String },
    /// File/module import graph (+ cycle detection).
    Deps,
    /// Structural search (e.g. "kind:function calls:db_query returns:Result").
    Search { query: Vec<String> },
    /// Token-bounded architectural overview.
    Summary,
    /// Find code by what it does, in plain language (hybrid BM25F + PageRank).
    /// Structural filters (kind:, lang:, file:, owner:) may be mixed in.
    Find { query: Vec<String> },
    /// PageRank-ranked repo map of the most important signatures, grouped by
    /// file. Optional focus symbols/files personalize the ranking.
    Map { focus: Vec<String> },
    /// Change impact of the working tree vs. a git base: changed symbols,
    /// transitive dependents, and the tests worth running.
    #[command(name = "diff-impact")]
    DiffImpact {
        /// Git base to diff against (default HEAD).
        #[arg(long)]
        base: Option<String>,
    },
    /// Watch the repo and incrementally re-index on every change.
    Watch {
        /// Quiet period that ends a burst of changes (ms).
        #[arg(long, default_value_t = 200)]
        debounce_ms: u64,
    },
    /// Report whether the index is behind the working tree (stat-only).
    Status,
    /// Start the MCP server over stdio.
    Serve {
        /// Serve the MCP protocol over stdio (default and only mode).
        #[arg(long, default_value_t = true)]
        mcp: bool,
    },
}

pub fn run(cli: Cli) -> Result<()> {
    let json = cli.json;
    let max_tokens = cli.max_tokens;

    match cli.command {
        Command::Index => {
            let mut store = open_store(&cli.path)?;
            let stats = index::build_index(&cli.path, &mut store).context("indexing failed")?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "files_indexed": stats.files_indexed,
                        "files_skipped": stats.files_skipped,
                        "files_removed": stats.files_removed,
                        "symbols": stats.symbols,
                        "edges": stats.edges,
                        "elapsed_ms": stats.elapsed_ms,
                    })
                );
            } else {
                println!(
                    "indexed {} file(s) ({} skipped, {} removed) — {} symbols, {} edges in {} ms",
                    stats.files_indexed,
                    stats.files_skipped,
                    stats.files_removed,
                    stats.symbols,
                    stats.edges,
                    stats.elapsed_ms
                );
                if stats.files_indexed == 0 && stats.files_skipped == 0 {
                    eprintln!(
                        "No supported files discovered under {}. Check extensions, permissions, \
                         .gitignore, .ignore and global Git excludes. Use the same -p path for status and summary.",
                        cli.path.display()
                    );
                }
            }
        }
        Command::Serve { mcp } => {
            anyhow::ensure!(mcp, "only --mcp (stdio) is supported");
            let path = cli.path.clone();
            crate::interfaces::mcp::serve_stdio(path)?;
        }
        Command::DiffImpact { base } => {
            // Refresh first so symbol spans match the working tree.
            let mut store = open_store(&cli.path)?;
            index::build_index(&cli.path, &mut store).context("indexing failed")?;
            let graph = store.load_graph()?;
            let changes = crate::diff::git_changes(&cli.path, base.as_deref())?;
            let base = base.unwrap_or_else(|| "HEAD".into());
            let r = crate::diff::diff_impact(&graph, &changes, &base, max_tokens);
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                let k = &r.risk;
                println!(
                    "# diff-impact vs {} — {} file(s), {} changed symbol(s) → {} impacted in {} file(s), {} test(s){}",
                    r.base,
                    k.files_changed,
                    k.symbols_changed,
                    k.symbols_impacted,
                    k.files_impacted,
                    k.tests_impacted,
                    if r.truncated { " (truncated)" } else { "" }
                );
                let section = |title: &str, items: &[query::SymbolView]| {
                    if items.is_empty() {
                        return;
                    }
                    println!("\n{title}:");
                    for v in items {
                        let d = v.depth.map(|d| format!("[d{d}] ")).unwrap_or_default();
                        println!("  {d}{} {} — {}:{}", v.kind, v.name, v.file, v.line_start);
                    }
                };
                section("changed", &r.changed_symbols);
                section("tests to run", &r.impacted_tests);
                section("impacted", &r.impacted);
            }
        }
        other => {
            // All remaining verbs are read-only queries over the loaded graph.
            if let Command::Watch { debounce_ms } = other {
                // Build (or catch up) first so the index is fresh from t0.
                let mut store = open_store(&cli.path)?;
                let s = index::build_index(&cli.path, &mut store).context("indexing failed")?;
                drop(store);
                eprintln!(
                    "codescope: watching {} ({} symbols, {} edges; initial pass {} ms) — Ctrl-C to stop",
                    cli.path.display(),
                    s.symbols,
                    s.edges,
                    s.elapsed_ms
                );
                return crate::watch::watch(
                    &cli.path,
                    std::time::Duration::from_millis(debounce_ms),
                    None,
                    |s| {
                        let line = serde_json::json!({
                            "files_indexed": s.files_indexed,
                            "files_removed": s.files_removed,
                            "elapsed_ms": s.elapsed_ms,
                        });
                        if json {
                            println!("{line}");
                        } else {
                            println!(
                                "re-indexed {} file(s), removed {} in {} ms",
                                s.files_indexed, s.files_removed, s.elapsed_ms
                            );
                        }
                    },
                );
            }
            let mut live = LiveGraph::open(&cli.path)?;
            if let Command::Status = other {
                let st = live.staleness();
                let age = live.index_age_ms();
                if json {
                    let mut v = serde_json::to_value(&st)?;
                    v["index_age_ms"] = age.into();
                    println!("{v}");
                } else if st.stale {
                    println!(
                        "stale: {} modified, {} added, {} removed (index age {} ms)",
                        st.modified, st.added, st.removed, age
                    );
                } else {
                    println!("fresh (index age {age} ms)");
                }
                return Ok(());
            }
            if !cli.no_refresh {
                live.check_interval = std::time::Duration::ZERO;
                let info = live.ensure_fresh();
                if info.refreshed && cli.verbose {
                    eprintln!(
                        "codescope: refreshed {} file(s) in {} ms",
                        info.files_changed,
                        info.refresh_ms.unwrap_or(0)
                    );
                }
            }
            let graph = live.graph();
            match other {
                Command::Callers { symbol, depth } => {
                    emit(query::callers(graph, &symbol, depth, max_tokens), json)
                }
                Command::Callees { symbol, depth } => {
                    emit(query::callees(graph, &symbol, depth, max_tokens), json)
                }
                Command::BlastRadius { target } => {
                    emit(query::blast_radius(graph, &target, max_tokens), json)
                }
                Command::Refs { symbol } => {
                    emit(query::references(graph, &symbol, max_tokens), json)
                }
                Command::Def { symbol } => {
                    emit(query::definition(graph, &symbol, max_tokens), json)
                }
                Command::Search { query } => emit(
                    query::structural_search(graph, &query.join(" "), max_tokens),
                    json,
                ),
                Command::Deps => {
                    let dg = query::dependency_graph(graph, max_tokens);
                    if json {
                        println!("{}", serde_json::to_string_pretty(&dg)?);
                    } else {
                        for e in &dg.edges {
                            println!(
                                "{} -> {}{}",
                                e.from_file,
                                e.import,
                                e.to_file
                                    .as_deref()
                                    .map(|f| format!(" ({f})"))
                                    .unwrap_or_default()
                            );
                        }
                        if !dg.cycles.is_empty() {
                            println!("\ncycles detected:");
                            for c in &dg.cycles {
                                println!("  {}", c.join(" -> "));
                            }
                        }
                    }
                }
                Command::Summary => {
                    let s = query::repo_summary(graph, max_tokens);
                    if json {
                        println!("{}", serde_json::to_string_pretty(&s)?);
                    } else {
                        println!("# Repo summary");
                        println!(
                            "{} files, {} symbols, {} edges",
                            s.file_count, s.symbol_count, s.edge_count
                        );
                        print!("languages: ");
                        println!(
                            "{}",
                            s.languages
                                .iter()
                                .map(|(l, n)| format!("{l} ({n})"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        let r = &s.resolution;
                        println!(
                            "call resolution: {}/{} bound, {} ambiguous ({:.0}% unambiguous)",
                            r.resolved,
                            r.call_sites,
                            r.ambiguous,
                            r.unambiguous_rate * 100.0
                        );
                        println!("\ntop modules:");
                        for m in &s.top_modules {
                            println!("  {:>4}  {}", m.symbols, m.file);
                        }
                        println!("\nkey symbols:");
                        for v in &s.key_symbols {
                            println!("  {} {} — {}:{}", v.kind, v.name, v.file, v.line_start);
                        }
                    }
                }
                Command::Find { query } => {
                    let idx = crate::search::SearchIndex::build(graph);
                    let r = crate::search::find(graph, &idx, &query.join(" "), max_tokens);
                    if json {
                        println!("{}", serde_json::to_string_pretty(&r)?);
                    } else {
                        println!(
                            "# find ({} result{}{})",
                            r.count,
                            if r.count == 1 { "" } else { "s" },
                            if r.truncated { ", truncated" } else { "" }
                        );
                        for v in &r.results {
                            let name = match &v.owner {
                                Some(o) => format!("{o}::{}", v.name),
                                None => v.name.clone(),
                            };
                            println!(
                                "  {:.2}  {} {name} — {}:{}",
                                v.score.unwrap_or(0.0),
                                v.kind,
                                v.file,
                                v.line_start
                            );
                            if let Some(d) = &v.doc {
                                let short: String = d.chars().take(100).collect();
                                println!("        {short}");
                            }
                        }
                    }
                }
                Command::Map { focus } => {
                    let m = query::repo_map(graph, &focus, max_tokens);
                    if json {
                        println!("{}", serde_json::to_string_pretty(&m)?);
                    } else {
                        for f in &m.files {
                            println!("{}:", f.file);
                            for s in &f.symbols {
                                println!("  {:>5}│ {}", s.line, s.signature);
                            }
                        }
                        if m.truncated {
                            println!("… (truncated at --max-tokens {max_tokens})");
                        }
                        if !m.suggestions.is_empty() {
                            println!(
                                "focus not found; did you mean: {}",
                                m.suggestions.join(", ")
                            );
                        }
                    }
                }
                _ => unreachable!("index/serve/diff-impact/watch/status handled above"),
            }
        }
    }
    Ok(())
}

fn open_store(root: &std::path::Path) -> Result<Store> {
    Store::open(&index_path(root)).context("failed to open index store")
}

/// Print a [`QueryResult`] in the requested format.
fn emit(result: QueryResult, json: bool) {
    if json {
        match serde_json::to_string_pretty(&result) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("error serializing result: {e}"),
        }
        return;
    }
    println!(
        "# {} ({} result{}{})",
        result.kind,
        result.count,
        if result.count == 1 { "" } else { "s" },
        if result.truncated { ", truncated" } else { "" }
    );
    if !result.suggestions.is_empty() {
        println!(
            "  no match — did you mean: {}",
            result.suggestions.join(", ")
        );
    }
    for v in &result.results {
        let depth = v.depth.map(|d| format!("[d{d}] ")).unwrap_or_default();
        let site = v
            .site_line
            .map(|l| format!(" @ line {l}"))
            .unwrap_or_default();
        let conf = match (v.confidence, v.ambiguity) {
            (Some(c), Some(n)) => format!(" ({c}, {n} other candidate(s))"),
            (Some(c), None) => format!(" ({c})"),
            _ => String::new(),
        };
        let name = match &v.owner {
            Some(o) => format!("{o}::{}", v.name),
            None => v.name.clone(),
        };
        println!(
            "  {depth}{} {name} — {}:{}-{}{site}{conf}",
            v.kind, v.file, v.line_start, v.line_end
        );
    }
}
