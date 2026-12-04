//! End-to-end integration tests for `temper abi` (exported symbol inventory, compatible additions,
//! breaking removals / vtable size changes, `fail_on_added`, `ignore_symbols`, and worktree
//! cleanup).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn have_tools() -> bool {
    let has_nm = ["llvm-nm", "nm"]
        .iter()
        .any(|p| Command::new(p).arg("--version").output().is_ok());
    let ok = has_nm
        && ["cmake", "c++", "git"]
            .iter()
            .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs cmake, c++, git, and nm/llvm-nm");
    }
    ok
}

fn temper(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GITHUB_STEP_SUMMARY", root.join("summary.md"))
        .output()
        .expect("failed to start temper")
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_project(root: &Path, core_cpp: &str) {
    fs::write(
        root.join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.20)
project(abi_demo CXX)
set(CMAKE_CXX_STANDARD 17)
add_library(core SHARED core.cpp)
add_executable(app main.cpp)
target_link_libraries(app PRIVATE core)
"#,
    )
    .unwrap();
    fs::write(root.join("core.cpp"), core_cpp).unwrap();
    fs::write(root.join("main.cpp"), "int main() { return 0; }\n").unwrap();
}

const BASE_CORE: &str = r#"
namespace api {
int add(int a, int b) { return a + b; }
namespace detail {
int helper() { return 7; }
}
struct Widget {
    int x = 0;
    virtual int value() const { return x; }
    virtual ~Widget() = default;
};
Widget* make_widget() { return new Widget(); }
}
"#;

#[test]
fn head_only_lists_shared_library_exported_symbols() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_project(dir.path(), BASE_CORE);

    let out = temper(dir.path(), &["abi"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    let json_text = fs::read_to_string(dir.path().join(".temper/out/abi/report.json")).unwrap();
    let v: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(v["command"], "abi");
    assert_eq!(v["verdict"], "pass");
    let libs = v["abi"].as_array().unwrap();
    assert_eq!(libs.len(), 1);
    assert_eq!(libs[0]["target"], "core");
    let syms = libs[0]["symbols"].as_array().unwrap();
    assert!(
        syms.iter()
            .any(|s| s["demangled"].as_str() == Some("api::add(int, int)")),
        "expected api::add in {syms:?}"
    );

    let md = fs::read_to_string(dir.path().join(".temper/out/abi/report.md")).unwrap();
    assert!(md.contains("## Shared-library ABI inventory"), "{md}");
    assert!(md.contains("| core |"), "{md}");
    let summary = fs::read_to_string(dir.path().join("summary.md")).unwrap();
    assert!(summary.contains("# temper abi: pass"), "{summary}");
}

#[test]
fn base_comparison_passes_on_compatible_addition() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    write_project(root, BASE_CORE);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    let compat =
        format!("{BASE_CORE}\nnamespace api {{ int sub(int a, int b) {{ return a - b; }} }}\n");
    write_project(root, &compat);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "add api::sub"]);

    let out = temper(root, &["abi", "--base", "HEAD~1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    let v: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/abi/report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(v["verdict"], "pass");
    let cmp = v["abi_comparison"].as_array().unwrap();
    assert_eq!(cmp.len(), 1);
    assert_eq!(cmp[0]["class"], "compatible");
    assert_eq!(cmp[0]["removed"].as_array().unwrap().len(), 0);
    assert_eq!(cmp[0]["changed"].as_array().unwrap().len(), 0);
    assert!(
        cmp[0]["added"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["demangled"].as_str() == Some("api::sub(int, int)"))
    );
}

#[test]
fn base_comparison_fails_on_signature_change_and_vtable_break() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    write_project(root, BASE_CORE);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    let breaking = r#"
namespace api {
int add(int a, long b) { return static_cast<int>(a + b); }
namespace detail {
int helper() { return 7; }
}
struct Widget {
    int x = 0;
    virtual int value() const { return x; }
    virtual int extra() const { return x + 1; }
    virtual ~Widget() = default;
};
Widget* make_widget() { return new Widget(); }
}
"#;
    write_project(root, breaking);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "break signature and vtable"]);

    let out = temper(root, &["abi", "--base", "HEAD~1", "--targets", "core"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");

    let v: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/abi/report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(v["verdict"], "fail");
    let cmp = &v["abi_comparison"][0];
    assert_eq!(cmp["class"], "breaking");
    assert!(
        cmp["removed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["demangled"].as_str() == Some("api::add(int, int)"))
    );
    assert!(
        cmp["changed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["demangled"].as_str() == Some("vtable for api::Widget"))
    );

    let md = fs::read_to_string(root.join(".temper/out/abi/report.md")).unwrap();
    assert!(md.contains("## ABI comparison"), "{md}");
    assert!(md.contains("### Symbol changes: core"), "{md}");

    let wt_dir = root.join(".temper/out/worktrees");
    if wt_dir.exists() {
        assert_eq!(fs::read_dir(&wt_dir).unwrap().count(), 0);
    }
}

#[test]
fn fail_on_added_and_ignore_symbols_config() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    write_project(root, BASE_CORE);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    // Remove api::detail::helper() and add api::sub(int, int).
    let updated = r#"
namespace api {
int add(int a, int b) { return a + b; }
int sub(int a, int b) { return a - b; }
struct Widget {
    int x = 0;
    virtual int value() const { return x; }
    virtual ~Widget() = default;
};
Widget* make_widget() { return new Widget(); }
}
"#;
    write_project(root, updated);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "drop detail helper and add sub"]);

    // Ignoring api::detail::* allows pass (default fail_on_added = false).
    fs::write(
        root.join("temper.toml"),
        "[abi]\nignore_symbols = [\"api::detail::*\"]\n",
    )
    .unwrap();
    let ok = temper(root, &["abi", "--base", "HEAD~1"]);
    assert_eq!(
        ok.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // With fail_on_added = true, adding api::sub fails the gate.
    fs::write(
        root.join("temper.toml"),
        "[abi]\nignore_symbols = [\"api::detail::*\"]\nfail_on_added = true\n",
    )
    .unwrap();
    let fail = temper(root, &["abi", "--base", "HEAD~1"]);
    assert_eq!(
        fail.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&fail.stderr)
    );
}

#[test]
fn head_without_base_and_unknown_target_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("CMakeLists.txt"), "project(p CXX)\n").unwrap();
    let out = temper(dir.path(), &["abi", "--head", "HEAD"]);
    assert_eq!(out.status.code(), Some(2));
}
