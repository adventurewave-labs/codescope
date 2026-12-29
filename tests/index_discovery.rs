use std::fs;
use std::process::Command;

fn cli(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    let out = Command::new(env!("CARGO_BIN_EXE_codescope"))
        .current_dir(root)
        .args(["-p", "./api/app"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    out
}

#[test]
fn mixed_case_discovery_and_incremental_index() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("api/app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("Entry.Ts"), "export function hello() {}").unwrap();
    fs::write(app.join("Main.Go"), "package main\nfunc Run() {}").unwrap();
    fs::write(app.join("Mod.Py"), "def sample(): pass").unwrap();
    fs::write(app.join(".ignore"), "ignored.Ts\n").unwrap();
    fs::write(app.join("ignored.Ts"), "function skip() {}").unwrap();
    let out = cli(dir.path(), &["--json", "index"]);
    let stats: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["files_indexed"], 3);
    let out = cli(dir.path(), &["summary"]);
    let summary = String::from_utf8(out.stdout).unwrap();
    for lang in ["typescript", "go", "python"] {
        assert!(summary.contains(lang), "{summary}");
    }
    let out = cli(dir.path(), &["index"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("3 skipped"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("No supported files"));
}

#[test]
fn ignored_tree_explains_empty_index_without_changing_json() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("api/app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join(".gitignore"), "*.py\n").unwrap();
    fs::write(app.join("ignored.py"), "def skip(): pass").unwrap();
    let out = cli(dir.path(), &["index"]);
    let msg = String::from_utf8(out.stderr).unwrap();
    assert!(
        msg.contains("./api/app") && msg.contains(".gitignore"),
        "{msg}"
    );
    let out = cli(dir.path(), &["--json", "index"]);
    let stats: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["files_indexed"], 0);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("No supported files"));
}
