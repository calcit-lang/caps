use cirru_edn::Edn;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "calcit-caps-contract-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create caps contract test directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "failed to remove caps contract test directory {}: {error}",
                self.0.display()
            );
        }
    }
}

fn run_caps(args: &[&str], modules_dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_caps"))
        .args(args)
        .env("CALCIT_MODULES_DIR", modules_dir)
        .output()
        .expect("run caps")
}

fn run_git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git fixture command")
}

fn initialize_git_fixture(repo: &Path) {
    let init = run_git(repo, &["init", "-b", "main"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(
        run_git(repo, &["config", "user.name", "Caps Tests"])
            .status
            .success()
    );
    assert!(
        run_git(
            repo,
            &["config", "user.email", "caps-tests@example.invalid"]
        )
        .status
        .success()
    );
    assert!(run_git(repo, &["add", "deps.cirru"]).status.success());
    let commit = run_git(repo, &["commit", "-m", "fixture"]);
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

fn snapshot_files(paths: &[PathBuf]) -> Vec<(PathBuf, Vec<u8>)> {
    paths
        .iter()
        .map(|path| {
            (
                path.clone(),
                fs::read(path).unwrap_or_else(|error| {
                    panic!("failed to snapshot {}: {error}", path.display())
                }),
            )
        })
        .collect()
}

fn assert_files_unchanged(snapshots: &[(PathBuf, Vec<u8>)]) {
    for (path, expected) in snapshots {
        assert_eq!(
            fs::read(path)
                .unwrap_or_else(|error| panic!("failed to re-read {}: {error}", path.display())),
            *expected,
            "workspace planning modified {}",
            path.display()
        );
    }
}

#[test]
fn top_level_help_keeps_the_public_command_surface() {
    let test_dir = TestDir::new("help");
    let output = run_caps(&["--help"], &test_dir.path().join("modules"));
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 help output");
    for command in [
        "outdated", "upgrade", "download", "add", "remove", "tree", "why", "version", "status",
        "verify", "reset", "clean",
    ] {
        assert!(
            stdout
                .lines()
                .any(|line| line.trim_start().starts_with(command)),
            "missing command `{command}` in:\n{stdout}"
        );
    }
}

#[test]
fn version_flag_reports_caps_instead_of_calcit() {
    let test_dir = TestDir::new("caps-version");
    let output = run_caps(&["--version"], &test_dir.path().join("modules"));
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 version output");
    assert_eq!(stdout, format!("caps {}\n", env!("CARGO_PKG_VERSION")));
}

#[test]
fn outdated_updates_only_after_explicit_confirmation() {
    for (label, input, auto_yes, expected_update) in [
        ("eof", "", false, false),
        ("empty", "\n", false, false),
        ("no", "n\n", false, false),
        ("yes-short", "y\n", false, true),
        ("yes-long", "YeS\n", false, true),
        ("flag", "", true, true),
    ] {
        let dir = TestDir::new(label);
        let deps = dir.path().join("custom.cirru");
        let original = "{} (:version |1.2.3) (:calcit-version |0.42.1) (:dependencies $ {})\n";
        fs::write(&deps, original).expect("write dependency fixture");
        let mut command = Command::new(env!("CARGO_BIN_EXE_caps"));
        command
            .current_dir(dir.path())
            .env("CALCIT_MODULES_DIR", dir.path().join("modules"))
            .args(["--calcit-version", "0.43.0", "custom.cirru", "outdated"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if auto_yes {
            command.arg("-y");
        }
        let mut child = command.spawn().expect("run caps outdated");
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(input.as_bytes()).expect("write response");
        drop(stdin);
        let output = child.wait_with_output().expect("wait for caps");
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = fs::read_to_string(&deps).expect("read dependency fixture");
        if expected_update {
            assert!(
                actual.contains(":calcit-version |0.43.0"),
                "{label}: {actual}"
            );
            assert!(actual.contains(":version |1.2.3"), "{label}: {actual}");
        } else {
            assert_eq!(actual, original, "{label} changed the manifest");
            assert!(
                !String::from_utf8_lossy(&output.stdout)
                    .contains("Downloading updated dependencies")
            );
            assert!(
                !dir.path().join("module-caches/git").exists(),
                "{label} downloaded module revisions"
            );
            assert!(
                !dir.path().join(".calcit/modules").exists(),
                "{label} created a project module view"
            );
        }
    }

    let dir = TestDir::new("already-current");
    let deps = dir.path().join("deps.cirru");
    let original = "{} (:version |1.2.3) (:calcit-version |0.43.0) (:dependencies $ {})\n";
    fs::write(&deps, original).expect("write current manifest");
    let output = Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(dir.path())
        .env("CALCIT_MODULES_DIR", dir.path().join("modules"))
        .args(["--calcit-version", "0.43.0", "outdated"])
        .stdin(Stdio::null())
        .output()
        .expect("run caps outdated");
    assert!(output.status.success());
    assert_eq!(fs::read_to_string(deps).unwrap(), original);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Update deps.cirru?"));
}

#[test]
fn version_get_reads_the_explicit_deps_file_without_mutation() {
    let test_dir = TestDir::new("version-get");
    let deps_file = test_dir.path().join("deps.cirru");
    let source = "{} (:version |1.2.3) (:dependencies $ {})\n";
    fs::write(&deps_file, source).expect("write deps.cirru");

    let output = run_caps(
        &[
            deps_file.to_str().expect("UTF-8 temporary path"),
            "version",
            "get",
        ],
        &test_dir.path().join("modules"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("UTF-8 version output"),
        "1.2.3\n"
    );
    assert_eq!(
        fs::read_to_string(deps_file).expect("read unchanged deps.cirru"),
        source
    );
}

/// Collects every backtick-quoted `caps ...` command printed on stderr.
#[cfg(unix)]
fn printed_caps_commands(stderr: &str) -> Vec<String> {
    stderr
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|command| command.starts_with("caps "))
        .map(str::to_owned)
        .collect()
}

/// Runs `caps version get` without `:version`, then executes each printed
/// initialization hint through a real POSIX shell (calcit-lang/caps#12).
#[cfg(unix)]
fn assert_version_init_hints_execute(label: &str, relative_deps: Option<&str>, version: &str) {
    let test_dir = TestDir::new(label);
    let modules_dir = test_dir.path().join("modules");
    let deps_path = test_dir.path().join(relative_deps.unwrap_or("deps.cirru"));
    fs::create_dir_all(deps_path.parent().expect("deps parent")).expect("create deps dir");
    fs::write(&deps_path, "{} (:dependencies $ {})\n").expect("write deps file");

    let mut get_args: Vec<&str> = relative_deps.into_iter().collect();
    get_args.extend(["version", "get"]);
    let output = Command::new(env!("CARGO_BIN_EXE_caps"))
        .args(&get_args)
        .current_dir(test_dir.path())
        .env("CALCIT_MODULES_DIR", &modules_dir)
        .output()
        .expect("run caps version get");
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    let hints = printed_caps_commands(&stderr);
    assert_eq!(hints.len(), 2, "expected warning and error hints: {stderr}");

    for hint in hints {
        fs::write(&deps_path, "{} (:dependencies $ {})\n").expect("reset deps file");
        let command = hint.replacen("<version>", version, 1);
        let script = format!("\"$CAPS_BIN\"{}", command.strip_prefix("caps").unwrap());
        let run = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .current_dir(test_dir.path())
            .env("CAPS_BIN", env!("CARGO_BIN_EXE_caps"))
            .env("CALCIT_MODULES_DIR", &modules_dir)
            .output()
            .expect("run printed hint");
        assert!(
            run.status.success(),
            "printed hint `{hint}` failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let updated = fs::read_to_string(&deps_path).expect("read updated deps file");
        assert!(
            updated.contains(&format!(":version |{version}")),
            "hint `{hint}` did not update {}: {updated}",
            deps_path.display()
        );
    }
}

#[cfg(unix)]
#[test]
fn version_init_hint_executes_for_the_default_deps_file() {
    assert_version_init_hints_execute("hint-default", None, "0.1.0");
}

#[cfg(unix)]
#[test]
fn version_init_hint_executes_for_a_custom_deps_file() {
    assert_version_init_hints_execute("hint-custom", Some("sub dir/my-deps.cirru"), "0.2.0");
}

#[test]
fn missing_explicit_deps_file_is_a_failure() {
    let test_dir = TestDir::new("missing-input");
    let deps_file = test_dir.path().join("missing.cirru");
    let output = run_caps(
        &[
            deps_file.to_str().expect("UTF-8 temporary path"),
            "version",
            "get",
        ],
        &test_dir.path().join("modules"),
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .expect("UTF-8 missing-file error")
            .contains(&format!("Error: no {} found!", deps_file.display()))
    );
}

#[test]
fn workspace_tree_plans_stable_layers_without_mutation() {
    let test_dir = TestDir::new("workspace-plan");
    let workspace = test_dir.path().join("workspace.cirru");
    let projects = [
        (
            "base",
            "{} (:version |1.1.0) (:calcit-version |0.15.8) (:dependencies $ {})\n",
        ),
        (
            "middle",
            "{} (:version |2.0.0) (:calcit-version |0.15.8) (:dependencies $ {} (|org/base |1.1.0))\n",
        ),
        (
            "released-consumer",
            "{} (:version |3.0.0) (:calcit-version |0.15.8) (:dependencies $ {} (|org/base |v1.0.0))\n",
        ),
        (
            "app",
            "{} (:version |4.0.0) (:calcit-version |0.15.7) (:dependencies $ {} (|org/middle |main))\n",
        ),
        (
            "source",
            "{} (:version |5.0.0) (:calcit-version |0.15.7) (:dependencies $ {})\n",
        ),
        (
            "tool",
            "{} (:version |6.0.0) (:calcit-version |0.15.7) (:dependencies $ {})\n",
        ),
        (
            "archived",
            "{} (:version |7.0.0) (:calcit-version |0.15.8) (:dependencies $ {} (|org/base |main))\n",
        ),
        (
            "excluded",
            "{} (:version |8.0.0) (:calcit-version |0.15.8) (:dependencies $ {})\n",
        ),
        (
            "blocked-consumer",
            "{} (:version |9.0.0) (:calcit-version |0.15.8) (:dependencies $ {} (|org/archived |7.0.0) (|org/excluded |8.0.0))\n",
        ),
    ];
    let mut input_paths = Vec::new();
    for (name, deps) in projects {
        let path = test_dir.path().join(name);
        fs::create_dir_all(&path).expect("create fixture project");
        let deps_path = path.join("deps.cirru");
        fs::write(&deps_path, deps).expect("write fixture deps.cirru");
        input_paths.push(deps_path);
    }
    fs::write(
        &workspace,
        r#"{}
  :schema-version |1
  :target-calcit |0.15.8
  :projects $ []
    {} (:repository |org/base) (:path |base) (:latest-release |v1.1.0)
    {} (:repository |org/middle) (:path |middle) (:latest-release |2.0.0)
    {} (:repository |org/released-consumer) (:path |released-consumer) (:latest-release |3.0.0)
    {} (:repository |org/app) (:path |app) (:latest-release |4.0.0) (:protected true)
    {} (:repository |org/source) (:path |source) (:latest-release |5.0.0) (:source-migration true)
    {} (:repository |org/tool) (:path |tool) (:latest-release |6.0.0)
    {} (:repository |org/archived) (:path |archived) (:latest-release |7.0.0) (:state :archived)
    {} (:repository |org/excluded) (:path |excluded) (:latest-release |8.0.0) (:state :excluded)
    {} (:repository |org/blocked-consumer) (:path |blocked-consumer) (:latest-release |9.0.0)
"#,
    )
    .expect("write workspace inventory");
    let blocked_consumer_path = test_dir.path().join("blocked-consumer");
    initialize_git_fixture(&blocked_consumer_path);
    input_paths.push(blocked_consumer_path.join(".git/index"));
    fs::write(blocked_consumer_path.join("local.txt"), "dirty\n")
        .expect("create dirty fixture state");
    input_paths.push(workspace.clone());
    let modules_dir = test_dir.path().join("must-not-be-created");
    let json_inputs = snapshot_files(&input_paths);
    let output = run_caps(
        &[
            "tree",
            "--workspace",
            workspace.to_str().expect("UTF-8 temporary path"),
            "--format",
            "json",
        ],
        &modules_dir,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON plan");
    assert_eq!(
        plan["layers"],
        serde_json::json!([
            ["org/base", "org/blocked-consumer", "org/source", "org/tool"],
            ["org/middle", "org/released-consumer"],
            ["org/app"]
        ])
    );
    assert_eq!(plan["publish-first"], serde_json::json!(["org/middle"]));
    let projects = plan["projects"].as_array().expect("project list");
    let released_consumer = projects
        .iter()
        .find(|project| project["repository"] == "org/released-consumer")
        .expect("released dependency consumer");
    assert_eq!(released_consumer["classification"], "released-dependency");
    let source = projects
        .iter()
        .find(|project| project["repository"] == "org/source")
        .expect("source migration project");
    assert_eq!(source["classification"], "source-migration");
    let tool = projects
        .iter()
        .find(|project| project["repository"] == "org/tool")
        .expect("toolchain-only project");
    assert_eq!(tool["classification"], "toolchain-only");
    let app = projects
        .iter()
        .find(|project| project["repository"] == "org/app")
        .expect("app project");
    assert_eq!(app["protected"], true);
    assert_eq!(app["actionable-state"], "protected");
    assert_eq!(
        app["blocked-by"],
        serde_json::json!([{"repository": "org/middle", "reason": "unpublished-ref"}])
    );
    let blocked_consumer = projects
        .iter()
        .find(|project| project["repository"] == "org/blocked-consumer")
        .expect("blocked consumer");
    assert_eq!(
        blocked_consumer["blocked-by"],
        serde_json::json!([
            {"repository": "org/archived", "reason": "archived"},
            {"repository": "org/excluded", "reason": "excluded"}
        ])
    );
    assert_eq!(blocked_consumer["actionable-state"], "dirty");
    assert_eq!(blocked_consumer["local"]["available"], true);
    assert_eq!(blocked_consumer["local"]["branch"], "main");
    assert_eq!(blocked_consumer["local"]["dirty"], true);
    assert!(
        !modules_dir.exists(),
        "workspace planning must stay read-only"
    );
    assert_files_unchanged(&json_inputs);

    let remote_evidence = test_dir.path().join("remote-evidence.cirru");
    fs::write(
        &remote_evidence,
        r#"{}
  :schema-version |1
  :observed-at |2026-09-17T14:30:00Z
  :projects $ []
    {}
      :repository |org/base
      :archived false
      :default-branch |main
      :default-branch-commit |1111111111111111111111111111111111111111
      :calcit-version |0.15.8
      :latest-release |v1.1.0
    {}
      :repository |org/middle
      :archived false
      :default-branch |main
      :default-branch-commit |2222222222222222222222222222222222222222
      :calcit-version |0.15.7
      :pull-request $ {}
        :number 12
        :url |https://github.com/org/middle/pull/12
        :head-commit |aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        :merge-state |clean
        :checks-state |passing
        :review-state |approved
    {}
      :repository |org/released-consumer
      :pull-request $ {}
        :number 13
        :url |https://github.com/org/released-consumer/pull/13
        :head-commit |bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
        :merge-state |clean
        :checks-state |passing
        :review-state |pending
    {}
      :repository |org/source
      :pull-request $ {}
        :number 14
        :url |https://github.com/org/source/pull/14
        :head-commit |cccccccccccccccccccccccccccccccccccccccc
        :merge-state |conflicted
        :checks-state |unknown
        :review-state |unknown
    {}
      :repository |org/tool
      :pull-request $ {}
        :number 15
        :url |https://github.com/org/tool/pull/15
        :head-commit |dddddddddddddddddddddddddddddddddddddddd
        :merge-state |clean
        :checks-state |failing
        :review-state |approved
    {}
      :repository |org/app
      :pull-request $ {}
        :number 16
        :url |https://github.com/org/app/pull/16
        :head-commit |eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee
        :merge-state |clean
        :checks-state |passing
        :review-state |approved
"#,
    )
    .expect("write remote evidence");
    input_paths.push(remote_evidence.clone());
    let cirru_inputs = snapshot_files(&input_paths);
    let cirru_output = run_caps(
        &[
            "tree",
            "--workspace",
            workspace.to_str().expect("UTF-8 temporary path"),
            "--remote-evidence",
            remote_evidence
                .to_str()
                .expect("UTF-8 remote evidence path"),
        ],
        &modules_dir,
    );
    assert!(
        cirru_output.status.success(),
        "{}",
        String::from_utf8_lossy(&cirru_output.stderr)
    );
    let cirru = String::from_utf8(cirru_output.stdout).expect("UTF-8 Cirru EDN plan");
    let parsed = cirru_edn::parse(&cirru).expect("parse default Cirru EDN output");
    let plan = parsed.view_map().expect("plan map");
    assert_eq!(plan.get_or_nil("schema-version"), cirru_edn::Edn::str("1"));
    assert_eq!(
        plan.get_or_nil("remote-evidence-observed-at"),
        cirru_edn::Edn::str("2026-09-17T14:30:00Z")
    );
    assert_eq!(
        plan.get_or_nil("layers"),
        cirru_edn::parse(
            "[] ([] |org/base |org/blocked-consumer |org/source |org/tool) ([] |org/middle |org/released-consumer) ([] |org/app)"
        )
        .expect("expected Cirru layers")
    );
    assert_eq!(
        plan.get_or_nil("publish-first"),
        cirru_edn::parse("[] |org/middle").expect("expected Cirru publish-first")
    );
    let app = plan
        .get_or_nil("projects")
        .view_list()
        .expect("Cirru project list")
        .0
        .into_iter()
        .find(|project| {
            project.view_map().is_ok_and(|project| {
                project.get_or_nil("repository") == cirru_edn::Edn::str("org/app")
            })
        })
        .expect("Cirru app project")
        .view_map()
        .expect("Cirru app map");
    assert_eq!(
        app.get_or_nil("blocked-by"),
        cirru_edn::parse("[] $ {} (:reason |unpublished-ref) (:repository |org/middle)")
            .expect("expected Cirru blocker")
    );
    let project_states = plan
        .get_or_nil("projects")
        .view_list()
        .expect("Cirru project list")
        .0
        .into_iter()
        .map(|project| {
            let project = project.view_map().expect("Cirru project map");
            let Edn::Str(repository) = project.get_or_nil("repository") else {
                panic!("Cirru project repository must be a string")
            };
            let Edn::Str(state) = project.get_or_nil("actionable-state") else {
                panic!("Cirru project actionable-state must be a string")
            };
            (repository.to_string(), state.to_string())
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    for (repository, state) in [
        ("org/base", "fetch-needed"),
        ("org/middle", "pr-exists"),
        ("org/released-consumer", "review-required"),
        ("org/source", "conflicted"),
        ("org/tool", "checks-failed"),
        ("org/app", "protected"),
        ("org/archived", "archived"),
        ("org/excluded", "excluded"),
        ("org/blocked-consumer", "dirty"),
    ] {
        assert_eq!(
            project_states.get(repository).map(String::as_str),
            Some(state),
            "unexpected state for {repository}"
        );
    }
    assert!(!modules_dir.exists(), "Cirru planning must stay read-only");
    assert_files_unchanged(&cirru_inputs);
}

#[test]
fn workspace_tree_rejects_invalid_inventory_without_touching_cache() {
    let test_dir = TestDir::new("workspace-invalid");
    let workspace = test_dir.path().join("workspace.cirru");
    fs::write(
        &workspace,
        "{} (:schema-version |2) (:target-calcit |0.15.8) (:projects $ [])\n",
    )
    .expect("write invalid workspace inventory");
    let modules_dir = test_dir.path().join("must-not-be-created");
    let output = run_caps(
        &[
            "tree",
            "--workspace",
            workspace.to_str().expect("UTF-8 temporary path"),
        ],
        &modules_dir,
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .expect("UTF-8 inventory error")
            .contains("unsupported workspace inventory :schema-version 2")
    );
    assert!(!modules_dir.exists());
}

#[test]
fn workspace_tree_accepts_json_remote_evidence_and_rejects_unknown_states() {
    let test_dir = TestDir::new("workspace-remote-json");
    let project_dir = test_dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create fixture project");
    let deps_file = project_dir.join("deps.cirru");
    fs::write(
        &deps_file,
        "{} (:version |1.0.0) (:calcit-version |0.15.7) (:dependencies $ {})\n",
    )
    .expect("write fixture deps.cirru");
    let workspace = test_dir.path().join("workspace.cirru");
    fs::write(
        &workspace,
        "{} (:schema-version |1) (:target-calcit |0.15.8) (:projects $ [] ({} (:repository |org/project) (:path |project) (:latest-release |1.0.0)))\n",
    )
    .expect("write workspace inventory");
    let evidence = test_dir.path().join("remote-evidence.json");
    fs::write(
        &evidence,
        r#"{
  "schema-version": "1",
  "observed-at": "2026-09-17T15:00:00Z",
  "projects": [{
    "repository": "org/project",
    "default-branch": "main",
    "default-branch-commit": "1111111111111111111111111111111111111111",
    "calcit-version": "0.15.8",
    "pull-request": {
      "number": 1,
      "url": "https://github.com/org/project/pull/1",
      "head-commit": "2222222222222222222222222222222222222222",
      "merge-state": "conflicted",
      "checks-state": "failing",
      "review-state": "changes-requested"
    }
  }]
}
"#,
    )
    .expect("write JSON remote evidence");
    let modules_dir = test_dir.path().join("must-not-be-created");
    let inputs = snapshot_files(&[workspace.clone(), deps_file.clone(), evidence.clone()]);
    let output = run_caps(
        &[
            "tree",
            "--workspace",
            workspace.to_str().expect("UTF-8 workspace path"),
            "--remote-evidence",
            evidence.to_str().expect("UTF-8 evidence path"),
            "--format",
            "json",
        ],
        &modules_dir,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON plan");
    assert_eq!(plan["remote-evidence-observed-at"], "2026-09-17T15:00:00Z");
    assert_eq!(plan["projects"][0]["actionable-state"], "fetch-needed");
    assert_files_unchanged(&inputs);
    assert!(!modules_dir.exists());

    fs::write(
        &evidence,
        r#"{
  "schema-version": "1",
  "observed-at": "2026-09-17T15:00:00Z",
  "projects": [{
    "repository": "org/project",
    "pull-request": {
      "number": 1,
      "url": "https://github.com/org/project/pull/1",
      "head-commit": "2222222222222222222222222222222222222222",
      "merge-state": "surprise",
      "checks-state": "passing",
      "review-state": "approved"
    }
  }]
}
"#,
    )
    .expect("write malformed JSON remote evidence");
    let malformed_inputs = snapshot_files(&[workspace, deps_file, evidence.clone()]);
    let output = run_caps(
        &[
            "tree",
            "--workspace",
            test_dir
                .path()
                .join("workspace.cirru")
                .to_str()
                .expect("UTF-8 workspace path"),
            "--remote-evidence",
            evidence.to_str().expect("UTF-8 evidence path"),
        ],
        &modules_dir,
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .expect("UTF-8 remote evidence error")
            .contains(":merge-state has unsupported value surprise")
    );
    assert_files_unchanged(&malformed_inputs);
    assert!(!modules_dir.exists());
}

#[test]
fn tree_format_requires_workspace_mode() {
    let test_dir = TestDir::new("tree-format-scope");
    let modules_dir = test_dir.path().join("must-not-be-created");
    let output = run_caps(&["tree", "--format", "json"], &modules_dir);
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .expect("UTF-8 option error")
            .contains("tree --format and --remote-evidence require --workspace")
    );
    assert!(!modules_dir.exists());
}

#[test]
fn workspace_tree_rejects_malformed_project_versions_and_dependencies() {
    let test_dir = TestDir::new("workspace-project-validation");
    let project_dir = test_dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create fixture project");
    let deps_file = project_dir.join("deps.cirru");
    let workspace = test_dir.path().join("workspace.cirru");
    fs::write(
        &workspace,
        "{} (:schema-version |1) (:target-calcit |0.15.8) (:projects $ [] ({} (:repository |org/project) (:path |project) (:latest-release |1.0.0)))\n",
    )
    .expect("write workspace inventory");
    let modules_dir = test_dir.path().join("must-not-be-created");
    for (deps, expected) in [
        (
            "{} (:version |broken) (:calcit-version |0.15.8) (:dependencies $ {})\n",
            ":version for org/project",
        ),
        (
            "{} (:version |1.0.0) (:calcit-version |broken) (:dependencies $ {})\n",
            ":calcit-version for org/project",
        ),
        (
            "{} (:version |1.0.0) (:calcit-version |0.15.8) (:dependencies $ {} (|org/../outside |1.0.0))\n",
            "invalid dependency org/../outside",
        ),
    ] {
        fs::write(&deps_file, deps).expect("write malformed deps.cirru");
        let output = run_caps(
            &[
                "tree",
                "--workspace",
                workspace.to_str().expect("UTF-8 temporary path"),
            ],
            &modules_dir,
        );
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).expect("UTF-8 validation error");
        assert!(
            stderr.contains(expected) && stderr.contains(deps_file.to_str().unwrap()),
            "expected `{expected}` and deps path in:\n{stderr}"
        );
    }
    assert!(!modules_dir.exists());
}

#[test]
fn verify_rejects_invalid_or_conflicting_target_and_world_flags() {
    let dir = TestDir::new("verify-target-flags");
    let deps = dir.path().join("deps.cirru");
    fs::write(
        &deps,
        "{} (:version |0.1.0) (:calcit-version |0.60.1) (:dependencies $ {})\n",
    )
    .expect("write deps");

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_caps"))
            .current_dir(dir.path())
            .env("CALCIT_MODULES_DIR", dir.path().join("modules"))
            .args(["--calcit-version", "0.60.1"])
            .args(args)
            .output()
            .expect("run caps verify")
    };

    assert!(run(&["verify", "--target", "wasm"]).status.success());
    assert!(run(&["verify", "--world", "realtime"]).status.success());

    let conflict = run(&["verify", "--target", "wasm", "--world", "http"]);
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("not both"));

    let bad_target = run(&["verify", "--target", "unknown"]);
    assert!(!bad_target.status.success());
    assert!(String::from_utf8_lossy(&bad_target.stderr).contains("unsupported `--target`"));

    let bad_world = run(&["verify", "--world", "unknown"]);
    assert!(!bad_world.status.success());
    assert!(String::from_utf8_lossy(&bad_world.stderr).contains("unsupported `--world`"));
}

#[test]
fn upgrade_all_preserves_top_level_package_and_targets_fields() {
    let dir = TestDir::new("upgrade-preserves-package");
    let deps_path = dir.path().join("deps.cirru");
    fs::write(
        &deps_path,
        "{} (:package |reel) (:version |0.6.10) (:calcit-version |0.13.75) (:targets $ [] :browser :node)\n  :dependencies $ {}\n",
    )
    .expect("write deps.cirru");

    let output = Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(dir.path())
        .env("CALCIT_MODULES_DIR", dir.path().join("modules"))
        .args([
            deps_path.to_str().expect("UTF-8 deps path"),
            "--calcit-version",
            "0.14.0",
            "upgrade",
            "--all",
        ])
        .output()
        .expect("run caps upgrade --all");
    assert!(
        output.status.success(),
        "upgrade --all failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let updated = fs::read_to_string(&deps_path).expect("read updated deps.cirru");
    let parsed = cirru_edn::parse(&updated).expect("parse updated deps.cirru");
    let map = parsed.view_map().expect("deps.cirru map");
    assert_eq!(map.get_or_nil("package"), Edn::str("reel"));
    assert_eq!(map.get_or_nil("version"), Edn::str("0.6.10"));
    assert_eq!(map.get_or_nil("calcit-version"), Edn::str("0.14.0"));
    assert_eq!(
        map.get_or_nil("targets"),
        Edn::from(vec![Edn::tag("browser"), Edn::tag("node")])
    );
}

#[test]
fn local_candidate_override_supports_install_tree_why_status_verify_and_dirty_tracking() {
    let dir = TestDir::new("local-candidate-flow");
    let modules_dir = dir.path().join("modules");
    let cache_root = dir.path().join("module-caches");

    let consumer_dir = dir.path().join("consumer");
    let ui_candidate = dir.path().join("respo-ui.calcit");
    let respo_candidate = dir.path().join("respo.calcit");
    fs::create_dir_all(&consumer_dir).expect("create consumer dir");
    fs::create_dir_all(&ui_candidate).expect("create ui candidate dir");
    fs::create_dir_all(&respo_candidate).expect("create respo candidate dir");

    let consumer_deps = consumer_dir.join("deps.cirru");
    let consumer_deps_content = "{} (:version |0.0.37) (:calcit-version |0.30.1)\n  :dependencies $ {}\n    |Respo/respo-ui.calcit |0.7.41\n    |Respo/respo.calcit |0.16.100\n";
    fs::write(&consumer_deps, consumer_deps_content).expect("write consumer deps");

    fs::write(
        ui_candidate.join("deps.cirru"),
        "{} (:version |0.8.0-rc.1) (:calcit-version |0.30.1) (:dependencies $ {} (|Respo/respo.calcit |0.16.124))\n",
    )
    .expect("write ui candidate deps");
    fs::write(
        ui_candidate.join("calcit.cirru"),
        "{} (:package |respo-ui) (:targets $ [] :browser :node)\n",
    )
    .expect("write ui candidate snapshot");
    initialize_git_fixture(&ui_candidate);
    assert!(
        run_git(&ui_candidate, &["add", "calcit.cirru"])
            .status
            .success()
    );
    assert!(
        run_git(&ui_candidate, &["commit", "-m", "add snapshot"])
            .status
            .success()
    );
    let ui_commit = String::from_utf8(run_git(&ui_candidate, &["rev-parse", "HEAD"]).stdout)
        .expect("UTF-8 commit")
        .trim()
        .to_owned();

    fs::write(
        respo_candidate.join("deps.cirru"),
        "{} (:version |0.16.124) (:calcit-version |0.30.1) (:dependencies $ {})\n",
    )
    .expect("write respo candidate deps");
    initialize_git_fixture(&respo_candidate);

    let ui_override = format!("Respo/respo-ui.calcit={}", ui_candidate.display());
    let respo_override = format!("Respo/respo.calcit={}", respo_candidate.display());

    let run_consumer = |extra_args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_caps"))
            .current_dir(&consumer_dir)
            .env("CALCIT_MODULES_DIR", &modules_dir)
            .args([
                "--calcit-version",
                "0.30.1",
                "--override",
                &ui_override,
                "--override",
                &respo_override,
            ])
            .args(extra_args)
            .output()
            .expect("run caps with local candidate overrides")
    };

    // 1. Default install creates an isolated project view without mutating deps.cirru or global cache.
    let install = run_consumer(&[]);
    assert!(
        install.status.success(),
        "install failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );
    let install_stdout = String::from_utf8_lossy(&install.stdout);
    let install_stderr = String::from_utf8_lossy(&install.stderr);
    assert!(
        install_stdout.contains("including 2 local candidate override(s)")
            && install_stdout.contains("caps reset"),
        "unexpected install stdout:\n{install_stdout}"
    );
    assert!(
        install_stderr.contains("local candidate override for Respo/respo-ui.calcit")
            && install_stderr.contains(&ui_commit)
            && install_stderr.contains("clean")
            && install_stderr.contains("replaces 0.7.41")
            && install_stderr.contains("selected Respo/respo.calcit@0.16.124")
            && install_stderr.contains("0.16.124 by Respo/respo-ui.calcit@local"),
        "unexpected install stderr:\n{install_stderr}"
    );
    assert_eq!(
        fs::read_to_string(&consumer_deps).expect("re-read consumer deps"),
        consumer_deps_content,
        "local candidate install must not mutate consumer deps.cirru"
    );
    assert!(
        !cache_root.exists(),
        "pure local candidate install must not mutate global module-caches"
    );

    let linked_ui = fs::canonicalize(consumer_dir.join(".calcit/modules/respo-ui.calcit"))
        .expect("resolve linked ui candidate");
    assert_eq!(
        linked_ui,
        fs::canonicalize(&ui_candidate).expect("canonical ui candidate")
    );
    let state_content = fs::read_to_string(consumer_dir.join(".calcit/caps-state.cirru"))
        .expect("read caps-state.cirru");
    let state_edn = cirru_edn::parse(&state_content).expect("parse caps-state.cirru");
    let state_map = state_edn.view_map().expect("state map");
    assert!(
        state_map.contains_key("local-candidates"),
        "caps-state.cirru should record :local-candidates"
    );
    let modules_map = state_map
        .get_or_nil("modules")
        .view_map()
        .expect("modules map");
    let ui_state = modules_map
        .get_or_nil("Respo/respo-ui.calcit")
        .view_map()
        .expect("ui module state");
    assert_eq!(
        ui_state.get_or_nil("source-kind"),
        Edn::tag("local-candidate")
    );
    assert_eq!(ui_state.get_or_nil("ref"), Edn::str("local"));
    assert_eq!(ui_state.get_or_nil("declared-ref"), Edn::str("0.7.41"));
    assert_eq!(ui_state.get_or_nil("commit"), Edn::str(ui_commit.as_str()));
    assert_eq!(ui_state.get_or_nil("dirty"), Edn::Bool(false));

    // 2. `tree` and `why` clearly show original declared refs vs active local candidates.
    let tree = run_consumer(&["tree"]);
    assert!(tree.status.success());
    let tree_stdout = String::from_utf8_lossy(&tree.stdout);
    assert!(
        tree_stdout.contains("Respo/respo-ui.calcit@local")
            && tree_stdout.contains("replaces 0.7.41")
            && tree_stdout.contains(&ui_commit)
            && tree_stdout.contains("Respo/respo.calcit@local")
            && tree_stdout.contains("replaces 0.16.124"),
        "unexpected tree output:\n{tree_stdout}"
    );

    let why = run_consumer(&["why", "Respo/respo.calcit"]);
    assert!(why.status.success());
    let why_stdout = String::from_utf8_lossy(&why.stdout);
    assert!(
        why_stdout.contains("candidate:")
            && why_stdout.contains("replaces: 0.16.124")
            && why_stdout.contains("0.16.100 by root")
            && why_stdout.contains("0.16.124 by Respo/respo-ui.calcit@local"),
        "unexpected why output:\n{why_stdout}"
    );

    // 3. `status` and `verify` succeed with honest candidate provenance and enforce target/toolchain gates.
    let status = run_consumer(&["status"]);
    assert!(status.status.success());
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("local candidate")
            && String::from_utf8_lossy(&status.stdout).contains("clean")
    );

    let verify = run_consumer(&["verify"]);
    assert!(verify.status.success());
    let verify_stdout = String::from_utf8_lossy(&verify.stdout);
    assert!(
        verify_stdout.contains("candidate: Respo/respo-ui.calcit")
            && verify_stdout.contains("not a release-grade immutable store verification"),
        "unexpected verify output:\n{verify_stdout}"
    );

    assert!(
        run_consumer(&["verify", "--target", "browser"])
            .status
            .success()
    );
    let wasm_verify = run_consumer(&["verify", "--target", "wasm"]);
    assert!(
        !wasm_verify.status.success(),
        "verify --target wasm should reject browser/node-only candidate"
    );

    let mismatched_toolchain = Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(&consumer_dir)
        .env("CALCIT_MODULES_DIR", &modules_dir)
        .args([
            "--calcit-version",
            "0.30.2",
            "--override",
            &ui_override,
            "--override",
            &respo_override,
            "verify",
            "--toolchain",
        ])
        .output()
        .expect("run verify --toolchain with mismatched version");
    assert!(!mismatched_toolchain.status.success());
    assert!(
        String::from_utf8_lossy(&mismatched_toolchain.stderr).contains("Calcit toolchain mismatch")
    );

    // 4. Local candidate dirty state is reported immediately.
    fs::write(ui_candidate.join("dirty.txt"), "uncommitted change\n")
        .expect("create dirty file in candidate");
    let dirty_verify = run_consumer(&["verify"]);
    assert!(dirty_verify.status.success());
    assert!(
        String::from_utf8_lossy(&dirty_verify.stdout).contains("dirty (1 change(s))"),
        "dirty candidate status should be reported:\n{}",
        String::from_utf8_lossy(&dirty_verify.stdout)
    );
}

#[test]
fn local_candidate_override_rejects_strict_incomparable_conflicts_unused_and_mutating_commands() {
    let dir = TestDir::new("local-candidate-guards");
    let modules_dir = dir.path().join("modules");
    let consumer_dir = dir.path().join("consumer");
    let a_dir = dir.path().join("a");
    let b_dir = dir.path().join("b");
    let leaf_dir = dir.path().join("leaf");
    let unused_dir = dir.path().join("unused");
    for path in [&consumer_dir, &a_dir, &b_dir, &leaf_dir, &unused_dir] {
        fs::create_dir_all(path).expect("create fixture dir");
    }

    let consumer_deps = consumer_dir.join("deps.cirru");
    let consumer_deps_content = "{} (:version |1.0.0) (:calcit-version |0.30.1)\n  :dependencies $ {}\n    |org/a |1.0.0\n    |org/b |1.0.0\n";
    fs::write(&consumer_deps, consumer_deps_content).expect("write consumer deps");
    fs::write(
        a_dir.join("deps.cirru"),
        "{} (:dependencies $ {} (|org/leaf |main))\n",
    )
    .expect("write a deps");
    fs::write(
        b_dir.join("deps.cirru"),
        "{} (:dependencies $ {} (|org/leaf |next))\n",
    )
    .expect("write b deps");
    fs::write(leaf_dir.join("deps.cirru"), "{} (:dependencies $ {})\n").expect("write leaf deps");

    let a_ov = format!("org/a={}", a_dir.display());
    let b_ov = format!("org/b={}", b_dir.display());
    let leaf_ov = format!("org/leaf={}", leaf_dir.display());
    let unused_ov = format!("org/unused={}", unused_dir.display());

    // Incomparable transitive refs must still fail even when org/leaf is overridden locally.
    let conflict = Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(&consumer_dir)
        .env("CALCIT_MODULES_DIR", &modules_dir)
        .args([
            "--calcit-version",
            "0.30.1",
            "--override",
            &a_ov,
            "--override",
            &b_ov,
            "--override",
            &leaf_ov,
            "tree",
        ])
        .output()
        .expect("run caps tree with incomparable transitive refs");
    assert!(!conflict.status.success());
    assert!(
        String::from_utf8_lossy(&conflict.stderr)
            .contains("cannot choose between incomparable refs for org/leaf"),
        "expected incomparable ref error:\n{}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    // Fix b to agree with a, then test --strict and unused override rejection.
    fs::write(
        b_dir.join("deps.cirru"),
        "{} (:dependencies $ {} (|org/leaf |main))\n",
    )
    .expect("align b deps");

    let strict = Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(&consumer_dir)
        .env("CALCIT_MODULES_DIR", &modules_dir)
        .args([
            "--calcit-version",
            "0.30.1",
            "--strict",
            "--override",
            &a_ov,
            "--override",
            &b_ov,
            "--override",
            &leaf_ov,
            "tree",
        ])
        .output()
        .expect("run strict caps tree with overrides");
    assert!(!strict.status.success());
    assert!(
        String::from_utf8_lossy(&strict.stderr)
            .contains("strict dependency resolution rejected warnings")
    );

    let unused = Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(&consumer_dir)
        .env("CALCIT_MODULES_DIR", &modules_dir)
        .args([
            "--calcit-version",
            "0.30.1",
            "--override",
            &a_ov,
            "--override",
            &b_ov,
            "--override",
            &leaf_ov,
            "--override",
            &unused_ov,
            "tree",
        ])
        .output()
        .expect("run caps tree with unused override");
    assert!(!unused.status.success());
    assert!(
        String::from_utf8_lossy(&unused.stderr).contains("local candidate override for org/unused")
    );

    // Mutating commands must reject --override without changing deps.cirru.
    for subcmd in [
        vec!["add", "org/a"],
        vec!["remove", "org/a"],
        vec!["version", "get"],
        vec!["clean"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_caps"))
            .current_dir(&consumer_dir)
            .env("CALCIT_MODULES_DIR", &modules_dir)
            .args(["--calcit-version", "0.30.1", "--override", &a_ov])
            .args(&subcmd)
            .output()
            .expect("run mutating subcommand with --override");
        assert!(
            !output.status.success(),
            "expected {subcmd:?} to reject --override"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--override is only supported for"),
            "unexpected stderr for {subcmd:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        fs::read_to_string(&consumer_deps).expect("re-read consumer deps"),
        consumer_deps_content
    );
}

/// Creates a local bare Git repository at `<remotes_dir>/<owner>/<repo>.git` with tagged commits.
fn create_remote_repo_with_tags(
    remotes_dir: &Path,
    work_dir: &Path,
    owner: &str,
    repo: &str,
    tags: &[(&str, &str)],
) -> std::collections::BTreeMap<String, String> {
    let bare_path = remotes_dir.join(owner).join(format!("{repo}.git"));
    fs::create_dir_all(bare_path.parent().expect("bare parent")).expect("create bare parent");
    let init_bare = Command::new("git")
        .args(["init", "--bare"])
        .arg(&bare_path)
        .output()
        .expect("git init --bare");
    assert!(
        init_bare.status.success(),
        "{}",
        String::from_utf8_lossy(&init_bare.stderr)
    );

    let clone_path = work_dir.join(format!("{owner}-{repo}-work"));
    fs::create_dir_all(&clone_path).expect("create work dir");
    assert!(
        run_git(&clone_path, &["init", "-b", "main"])
            .status
            .success()
    );
    assert!(
        run_git(&clone_path, &["config", "user.name", "Caps Tests"])
            .status
            .success()
    );
    assert!(
        run_git(
            &clone_path,
            &["config", "user.email", "caps-tests@example.invalid"]
        )
        .status
        .success()
    );
    assert!(
        run_git(
            &clone_path,
            &[
                "remote",
                "add",
                "origin",
                bare_path.to_str().expect("UTF-8 bare path")
            ]
        )
        .status
        .success()
    );

    let mut tag_commits = std::collections::BTreeMap::new();
    for (tag, deps_content) in tags {
        fs::write(clone_path.join("deps.cirru"), deps_content).expect("write remote deps.cirru");
        fs::write(clone_path.join("marker.txt"), format!("{repo}@{tag}\n")).expect("write marker");
        assert!(run_git(&clone_path, &["add", "."]).status.success());
        let commit = run_git(&clone_path, &["commit", "-m", &format!("release {tag}")]);
        assert!(
            commit.status.success(),
            "{}",
            String::from_utf8_lossy(&commit.stderr)
        );
        let sha = String::from_utf8(run_git(&clone_path, &["rev-parse", "HEAD"]).stdout)
            .expect("UTF-8 sha")
            .trim()
            .to_owned();
        assert!(run_git(&clone_path, &["tag", tag]).status.success());
        tag_commits.insert((*tag).to_owned(), sha);
    }
    let push_branches = run_git(&clone_path, &["push", "origin", "--all"]);
    assert!(
        push_branches.status.success(),
        "{}",
        String::from_utf8_lossy(&push_branches.stderr)
    );
    let push_tags = run_git(&clone_path, &["push", "origin", "--tags"]);
    assert!(
        push_tags.status.success(),
        "{}",
        String::from_utf8_lossy(&push_tags.stderr)
    );
    tag_commits
}

fn run_caps_with_remotes(
    project_dir: &Path,
    modules_dir: &Path,
    remotes_dir: &Path,
    args: &[&str],
) -> Output {
    let remotes_url = format!("file://{}/", remotes_dir.display());
    Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(project_dir)
        .env("CALCIT_MODULES_DIR", modules_dir)
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", format!("url.{remotes_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", "https://github.com/")
        .env("GIT_CONFIG_KEY_1", format!("url.{remotes_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_1", "git@github.com:")
        .args(args)
        .output()
        .expect("run caps with local remotes")
}

#[test]
fn lockfile_generation_offline_cache_fast_path_and_locked_enforcement() {
    let dir = TestDir::new("lockfile-fast-path");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create project dir");

    let b_commits = create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-b",
        &[
            ("0.2.1", "{} (:version |0.2.1) (:dependencies $ {})\n"),
            ("0.2.2", "{} (:version |0.2.2) (:dependencies $ {})\n"),
        ],
    );
    let a_commits = create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-a",
        &[(
            "0.3.0",
            "{} (:version |0.3.0) (:dependencies $ {} (|org/lib-b |0.2.1))\n",
        )],
    );

    let deps_path = project_dir.join("deps.cirru");
    fs::write(
        &deps_path,
        "{} (:version |1.0.0) (:calcit-version |0.32.1)\n  :dependencies $ {}\n    |org/lib-a |0.3.0\n",
    )
    .expect("write deps.cirru");

    // 1. --locked must reject when caps.lock.cirru does not exist yet.
    let missing_lock = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--locked"],
    );
    assert!(!missing_lock.status.success());
    assert!(
        String::from_utf8_lossy(&missing_lock.stderr).contains("caps.lock.cirru is required"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&missing_lock.stderr)
    );

    // 2. Normal install without caps.lock.cirru succeeds (zero breakage) and writes caps.lock.cirru.
    let install = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1"],
    );
    assert!(
        install.status.success(),
        "install failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );
    let lockfile_path = project_dir.join("caps.lock.cirru");
    assert!(lockfile_path.exists(), "caps.lock.cirru should be created");
    let lock_content = fs::read_to_string(&lockfile_path).expect("read caps.lock.cirru");
    assert!(lock_content.contains(":schema-version |1"));
    assert!(lock_content.contains(&a_commits["0.3.0"]));
    assert!(lock_content.contains(&b_commits["0.2.1"]));

    // 3. Offline cache fast-path: point remotes to a nonexistent directory; caps --locked must still succeed
    //    because module-caches already contains the locked immutable commits (no `git ls-remote`).
    let unreachable_remotes = dir.path().join("unreachable-remotes");
    let offline = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &unreachable_remotes,
        &["--calcit-version", "0.32.1", "--locked"],
    );
    assert!(
        offline.status.success(),
        "offline fast-path failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&offline.stdout),
        String::from_utf8_lossy(&offline.stderr)
    );

    // 4. Modifying deps.cirru without updating caps.lock.cirru must be rejected by --locked
    //    without mutating caps.lock.cirru.
    fs::write(
        &deps_path,
        "{} (:version |1.0.0) (:calcit-version |0.32.1)\n  :dependencies $ {}\n    |org/lib-a |0.3.0\n    |org/lib-b |0.2.2\n",
    )
    .expect("update deps.cirru");
    let drifted = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--locked"],
    );
    assert!(!drifted.status.success());
    assert!(
        String::from_utf8_lossy(&drifted.stderr).contains("caps.lock.cirru is out of date"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&drifted.stderr)
    );
    assert_eq!(
        fs::read_to_string(&lockfile_path).expect("re-read lockfile"),
        lock_content,
        "--locked must not rewrite caps.lock.cirru"
    );
}

#[test]
fn semver_strict_allows_compatible_patch_promotion_and_rejects_breaking_splits() {
    let dir = TestDir::new("semver-strict");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create project dir");

    create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-b",
        &[
            ("0.2.1", "{} (:version |0.2.1) (:dependencies $ {})\n"),
            ("0.2.2", "{} (:version |0.2.2) (:dependencies $ {})\n"),
            ("0.3.0", "{} (:version |0.3.0) (:dependencies $ {})\n"),
        ],
    );
    create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-a",
        &[(
            "0.3.0",
            "{} (:version |0.3.0) (:dependencies $ {} (|org/lib-b |0.2.1))\n",
        )],
    );

    let deps_path = project_dir.join("deps.cirru");
    // Compatible patch split: lib-a@0.3.0 -> lib-b@0.2.1, root -> lib-b@0.2.2
    fs::write(
        &deps_path,
        "{} (:version |1.0.0) (:calcit-version |0.32.1)\n  :dependencies $ {}\n    |org/lib-a |0.3.0\n    |org/lib-b |0.2.2\n",
    )
    .expect("write compatible deps.cirru");

    let strict_ok = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--strict"],
    );
    assert!(
        strict_ok.status.success(),
        "caps --strict should allow compatible 0.2.1 -> 0.2.2 promotion:\nstderr:\n{}",
        String::from_utf8_lossy(&strict_ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&strict_ok.stderr).contains("SemVer-compatible promotion"),
        "expected promotion note in stderr:\n{}",
        String::from_utf8_lossy(&strict_ok.stderr)
    );

    // Subsequent --strict --locked must also pass.
    let strict_locked = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--strict", "--locked"],
    );
    assert!(
        strict_locked.status.success(),
        "caps --strict --locked failed:\n{}",
        String::from_utf8_lossy(&strict_locked.stderr)
    );

    // Legacy --strict-exact must still reject any version promotion.
    let strict_exact = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--strict-exact"],
    );
    assert!(!strict_exact.status.success());
    assert!(
        String::from_utf8_lossy(&strict_exact.stderr).contains("exact version mismatch"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&strict_exact.stderr)
    );

    // Breaking split: lib-a@0.3.0 -> lib-b@0.2.1, root -> lib-b@0.3.0 must be rejected by --strict.
    fs::write(
        &deps_path,
        "{} (:version |1.0.0) (:calcit-version |0.32.1)\n  :dependencies $ {}\n    |org/lib-a |0.3.0\n    |org/lib-b |0.3.0\n",
    )
    .expect("write breaking deps.cirru");
    let breaking = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--strict"],
    );
    assert!(!breaking.status.success());
    assert!(
        String::from_utf8_lossy(&breaking.stderr).contains("incompatible SemVer split"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&breaking.stderr)
    );
}

#[test]
fn tag_tampering_is_detected_and_recoverable_with_upgrade_lock_or_package() {
    let dir = TestDir::new("tag-tampering");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create project dir");

    create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-b",
        &[("0.2.1", "{} (:version |0.2.1) (:dependencies $ {})\n")],
    );

    let deps_path = project_dir.join("deps.cirru");
    let deps_content = "{} (:version |1.0.0) (:calcit-version |0.32.1)\n  :dependencies $ {}\n    |org/lib-b |0.2.1\n";
    fs::write(&deps_path, deps_content).expect("write deps.cirru");

    let initial = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1"],
    );
    assert!(initial.status.success());

    // Simulate tag re-pointing on the remote AND a fresh cache (e.g., new CI runner).
    let work_repo = work_dir.join("org-lib-b-work");
    fs::write(work_repo.join("tampered.txt"), "retagged\n").expect("write tampered file");
    assert!(run_git(&work_repo, &["add", "."]).status.success());
    assert!(
        run_git(&work_repo, &["commit", "-m", "retagged commit"])
            .status
            .success()
    );
    let new_sha = String::from_utf8(run_git(&work_repo, &["rev-parse", "HEAD"]).stdout)
        .expect("UTF-8 sha")
        .trim()
        .to_owned();
    assert!(
        run_git(&work_repo, &["tag", "-f", "0.2.1"])
            .status
            .success()
    );
    assert!(
        run_git(&work_repo, &["push", "origin", "-f", "refs/tags/0.2.1"])
            .status
            .success()
    );

    let fresh_modules_dir = dir.path().join("fresh/modules");
    let tampered_install = run_caps_with_remotes(
        &project_dir,
        &fresh_modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--ci"],
    );
    assert!(!tampered_install.status.success());
    let stderr = String::from_utf8_lossy(&tampered_install.stderr);
    assert!(
        stderr.contains("lockfile integrity mismatch"),
        "expected integrity mismatch error, got:\n{stderr}"
    );
    assert!(
        stderr.contains("caps upgrade org/lib-b") && stderr.contains("caps upgrade --lock"),
        "expected remediation commands in stderr, got:\n{stderr}"
    );

    // Recover via `caps upgrade --lock` without modifying deps.cirru.
    let refresh_lock = run_caps_with_remotes(
        &project_dir,
        &fresh_modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "upgrade", "--lock"],
    );
    assert!(
        refresh_lock.status.success(),
        "upgrade --lock failed:\n{}",
        String::from_utf8_lossy(&refresh_lock.stderr)
    );
    assert_eq!(
        fs::read_to_string(&deps_path).expect("re-read deps.cirru"),
        deps_content,
        "upgrade --lock must not modify deps.cirru"
    );
    let updated_lock = fs::read_to_string(project_dir.join("caps.lock.cirru"))
        .expect("read updated caps.lock.cirru");
    assert!(updated_lock.contains(&new_sha));

    // Also verify recovery via `caps upgrade <pkg>` when a tag is re-pointed again.
    fs::write(work_repo.join("tampered2.txt"), "retagged-2\n").expect("write tampered2 file");
    assert!(run_git(&work_repo, &["add", "."]).status.success());
    assert!(
        run_git(&work_repo, &["commit", "-m", "retagged commit 2"])
            .status
            .success()
    );
    let newer_sha = String::from_utf8(run_git(&work_repo, &["rev-parse", "HEAD"]).stdout)
        .expect("UTF-8 sha")
        .trim()
        .to_owned();
    assert!(
        run_git(&work_repo, &["tag", "-f", "0.2.1"])
            .status
            .success()
    );
    assert!(
        run_git(&work_repo, &["push", "origin", "-f", "refs/tags/0.2.1"])
            .status
            .success()
    );
    let third_modules_dir = dir.path().join("third/modules");
    let refresh_pkg = run_caps_with_remotes(
        &project_dir,
        &third_modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "upgrade", "org/lib-b"],
    );
    assert!(
        refresh_pkg.status.success(),
        "upgrade org/lib-b failed:\n{}",
        String::from_utf8_lossy(&refresh_pkg.stderr)
    );
    let updated_lock_2 = fs::read_to_string(project_dir.join("caps.lock.cirru"))
        .expect("read updated caps.lock.cirru");
    assert!(updated_lock_2.contains(&newer_sha));
}

#[test]
fn upgrade_all_updates_direct_dev_calcit_version_and_lockfile_in_one_command() {
    let dir = TestDir::new("upgrade-all-full");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create project dir");

    let lib_commits = create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-a",
        &[
            ("0.3.0", "{} (:version |0.3.0) (:dependencies $ {})\n"),
            ("0.3.1", "{} (:version |0.3.1) (:dependencies $ {})\n"),
        ],
    );
    let dev_commits = create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "dev-tool",
        &[
            ("0.1.0", "{} (:version |0.1.0) (:dependencies $ {})\n"),
            ("0.1.2", "{} (:version |0.1.2) (:dependencies $ {})\n"),
        ],
    );

    let deps_path = project_dir.join("deps.cirru");
    fs::write(
        &deps_path,
        "{} (:version |1.0.0) (:calcit-version |0.32.0)\n  :dependencies $ {} (|org/lib-a |0.3.0)\n  :dev-dependencies $ {} (|org/dev-tool |0.1.0)\n",
    )
    .expect("write deps.cirru");

    // Reject conflicting --all --lock combination.
    let conflict = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "upgrade", "--all", "--lock"],
    );
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("cannot combine --all and --lock"));

    let upgrade = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "upgrade", "--all"],
    );
    assert!(
        upgrade.status.success(),
        "upgrade --all failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&upgrade.stdout),
        String::from_utf8_lossy(&upgrade.stderr)
    );

    let deps_after = fs::read_to_string(&deps_path).expect("read deps.cirru");
    assert!(deps_after.contains(":calcit-version |0.32.1"));
    assert!(deps_after.contains("|org/lib-a |0.3.1"));
    assert!(deps_after.contains("|org/dev-tool |0.1.2"));

    let lock_after =
        fs::read_to_string(project_dir.join("caps.lock.cirru")).expect("read caps.lock.cirru");
    assert!(lock_after.contains(&lib_commits["0.3.1"]));
    assert!(lock_after.contains(&dev_commits["0.1.2"]));

    // Resulting lockfile must immediately pass `caps --strict --locked`.
    let locked_verify = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &[
            "--calcit-version",
            "0.32.1",
            "--strict",
            "--locked",
            "verify",
        ],
    );
    assert!(
        locked_verify.status.success(),
        "locked verify after upgrade --all failed:\n{}",
        String::from_utf8_lossy(&locked_verify.stderr)
    );
}

#[test]
fn offline_locked_install_succeeds_when_transitive_dep_promotes_lower_root_ref() {
    let dir = TestDir::new("offline-promoted-root");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create project dir");

    create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-b",
        &[
            ("0.2.1", "{} (:version |0.2.1) (:dependencies $ {})\n"),
            ("0.2.2", "{} (:version |0.2.2) (:dependencies $ {})\n"),
        ],
    );
    create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-a",
        &[(
            "0.3.0",
            "{} (:version |0.3.0) (:dependencies $ {} (|org/lib-b |0.2.2))\n",
        )],
    );

    // Root requests 0.2.1 while lib-a promotes lib-b to 0.2.2.
    fs::write(
        project_dir.join("deps.cirru"),
        "{} (:version |1.0.0) (:calcit-version |0.32.1)\n  :dependencies $ {}\n    |org/lib-a |0.3.0\n    |org/lib-b |0.2.1\n",
    )
    .expect("write deps.cirru");

    let initial = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1", "--strict"],
    );
    assert!(
        initial.status.success(),
        "initial install failed:\n{}",
        String::from_utf8_lossy(&initial.stderr)
    );

    // Now run completely offline with remotes unreachable; initial pass must seed
    // the locked 0.2.2 selection and avoid fetching unpromoted 0.2.1.
    let unreachable_remotes = dir.path().join("unreachable-remotes");
    let offline = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &unreachable_remotes,
        &["--calcit-version", "0.32.1", "--strict", "--locked"],
    );
    assert!(
        offline.status.success(),
        "offline promoted-root locked install failed:\n{}",
        String::from_utf8_lossy(&offline.stderr)
    );
}

#[test]
fn verify_validates_wasi_components_header_and_sha256() {
    use sha2::{Digest as _, Sha256};

    let dir = TestDir::new("wasi-components-verify");
    let project_dir = dir.path().join("project");
    let modules_dir = dir.path().join("modules");
    fs::create_dir_all(project_dir.join("components")).expect("create components dir");
    fs::create_dir_all(project_dir.join("wit")).expect("create wit dir");

    let valid_bytes = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00, 0x00, 0x00];
    let valid_sha = hex::encode(Sha256::digest(valid_bytes));
    let wasm_path = project_dir.join("components/calcit-markdown.wasm");
    fs::write(&wasm_path, valid_bytes).expect("write valid component");

    let deps_path = project_dir.join("deps.cirru");
    fs::write(
        &deps_path,
        format!(
            r#"{{}} (:version |0.1.0)
  :calcit-version |>=0.79.0
  :dependencies $ {{}}
  :wasi-components $ {{}}
    |calcit:markdown/render@0.1.0 $ {{}}
      :wit |wit/
      :component |components/calcit-markdown.wasm
      :sha256 |{valid_sha}
      :capabilities $ #{{}} :pure
"#
        ),
    )
    .expect("write deps.cirru");

    let ok = run_caps(
        &[
            deps_path.to_str().expect("utf8 deps path"),
            "--calcit-version",
            "0.79.0",
            "verify",
        ],
        &modules_dir,
    );
    assert!(
        ok.status.success(),
        "expected valid WASI component to verify cleanly:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    // Replace with core WebAssembly module header
    let core_bytes = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
    fs::write(&wasm_path, core_bytes).expect("write core module");
    let core_err = run_caps(
        &[
            deps_path.to_str().expect("utf8 deps path"),
            "--calcit-version",
            "0.79.0",
            "verify",
        ],
        &modules_dir,
    );
    assert!(!core_err.status.success());
    let stderr = String::from_utf8_lossy(&core_err.stderr);
    assert!(
        stderr.contains("raw core .wasm modules are not valid WASI Components"),
        "expected core module rejection in stderr, got: {stderr}"
    );

    // Replace with valid component header but mismatched SHA-256
    let altered_bytes = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00, 0xde, 0xad];
    let altered_sha = hex::encode(Sha256::digest(altered_bytes));
    fs::write(&wasm_path, altered_bytes).expect("write altered component");
    let sha_err = run_caps(
        &[
            deps_path.to_str().expect("utf8 deps path"),
            "--calcit-version",
            "0.79.0",
            "verify",
        ],
        &modules_dir,
    );
    assert!(!sha_err.status.success());
    let stderr = String::from_utf8_lossy(&sha_err.stderr);
    assert!(
        stderr.contains("SHA-256 mismatch")
            && stderr.contains(&valid_sha)
            && stderr.contains(&altered_sha),
        "expected SHA-256 mismatch with expected/actual hex digests in stderr, got: {stderr}"
    );
}

#[test]
fn upgrade_explicit_ref_updates_deps_lockfile_and_preserves_other_entries() {
    let dir = TestDir::new("upgrade-explicit-ref");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create project dir");

    let lib_a_commits = create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-a",
        &[
            ("0.5.0", "{} (:version |0.5.0) (:dependencies $ {})\n"),
            ("0.5.2", "{} (:version |0.5.2) (:dependencies $ {})\n"),
            ("0.6.0", "{} (:version |0.6.0) (:dependencies $ {})\n"),
        ],
    );
    let lib_b_commits = create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-b",
        &[
            ("0.1.0", "{} (:version |0.1.0) (:dependencies $ {})\n"),
            ("0.2.0", "{} (:version |0.2.0) (:dependencies $ {})\n"),
        ],
    );
    let dev_commits = create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "dev-tool",
        &[
            ("0.1.0", "{} (:version |0.1.0) (:dependencies $ {})\n"),
            ("0.1.5", "{} (:version |0.1.5) (:dependencies $ {})\n"),
        ],
    );

    let deps_path = project_dir.join("deps.cirru");
    let lock_path = project_dir.join("caps.lock.cirru");
    fs::write(
        &deps_path,
        "{} (:package |demo-app) (:version |1.0.0) (:calcit-version |0.32.1) (:targets $ [] :browser :node)\n  :dependencies $ {} (|org/lib-a |0.5.0) (|org/lib-b |0.1.0)\n  :dev-dependencies $ {} (|org/dev-tool |0.1.0)\n",
    )
    .expect("write deps.cirru");

    let initial = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1"],
    );
    assert!(
        initial.status.success(),
        "initial install failed:\n{}",
        String::from_utf8_lossy(&initial.stderr)
    );

    // --dry-run must preview the change without mutating deps.cirru or caps.lock.cirru.
    let before_dry_run = snapshot_files(&[deps_path.clone(), lock_path.clone()]);
    let dry_run = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["upgrade", "--dry-run", "org/lib-a@0.5.2"],
    );
    assert!(
        dry_run.status.success(),
        "upgrade --dry-run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&dry_run.stdout),
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert!(
        dry_stdout.contains("org/lib-a: 0.5.0 -> 0.5.2")
            && dry_stdout.contains("[dry-run] no files were modified."),
        "unexpected dry-run stdout:\n{dry_stdout}"
    );
    assert_files_unchanged(&before_dry_run);

    // Upgrade org/lib-a to explicit ref 0.5.2 (not latest 0.6.0).
    let upgrade_a = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["upgrade", "org/lib-a@0.5.2"],
    );
    assert!(
        upgrade_a.status.success(),
        "upgrade org/lib-a@0.5.2 failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&upgrade_a.stdout),
        String::from_utf8_lossy(&upgrade_a.stderr)
    );

    let deps_after_a = fs::read_to_string(&deps_path).expect("read deps.cirru");
    let parsed_a = cirru_edn::parse(&deps_after_a).expect("parse deps.cirru");
    let map_a = parsed_a.view_map().expect("deps.cirru map");
    assert_eq!(map_a.get_or_nil("package"), Edn::str("demo-app"));
    assert_eq!(map_a.get_or_nil("version"), Edn::str("1.0.0"));
    assert_eq!(map_a.get_or_nil("calcit-version"), Edn::str("0.32.1"));
    assert_eq!(
        map_a.get_or_nil("targets"),
        Edn::from(vec![Edn::tag("browser"), Edn::tag("node")])
    );
    let deps_map_a = map_a
        .get_or_nil("dependencies")
        .view_map()
        .expect("dependencies map");
    assert_eq!(deps_map_a.get_or_nil("org/lib-a"), Edn::str("0.5.2"));
    assert_eq!(deps_map_a.get_or_nil("org/lib-b"), Edn::str("0.1.0"));
    let dev_map_a = map_a
        .get_or_nil("dev-dependencies")
        .view_map()
        .expect("dev-dependencies map");
    assert_eq!(dev_map_a.get_or_nil("org/dev-tool"), Edn::str("0.1.0"));

    let lock_after_a = fs::read_to_string(&lock_path).expect("read caps.lock.cirru");
    assert!(lock_after_a.contains(&lib_a_commits["0.5.2"]));
    assert!(lock_after_a.contains(&lib_b_commits["0.1.0"]));
    assert!(lock_after_a.contains(&dev_commits["0.1.0"]));

    let verify_a = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &[
            "--calcit-version",
            "0.32.1",
            "--strict",
            "--locked",
            "verify",
        ],
    );
    assert!(
        verify_a.status.success(),
        "locked verify after upgrade failed:\n{}",
        String::from_utf8_lossy(&verify_a.stderr)
    );

    // Also support upgrading a :dev-dependencies entry via explicit ref.
    let upgrade_dev = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["upgrade", "org/dev-tool@0.1.5"],
    );
    assert!(
        upgrade_dev.status.success(),
        "upgrade org/dev-tool@0.1.5 failed:\n{}",
        String::from_utf8_lossy(&upgrade_dev.stderr)
    );
    let deps_after_dev = fs::read_to_string(&deps_path).expect("read deps.cirru");
    assert!(deps_after_dev.contains("|org/dev-tool |0.1.5"));
    assert!(deps_after_dev.contains("|org/lib-a |0.5.2"));
    assert!(deps_after_dev.contains("|org/lib-b |0.1.0"));
    let lock_after_dev = fs::read_to_string(&lock_path).expect("read caps.lock.cirru");
    assert!(lock_after_dev.contains(&dev_commits["0.1.5"]));

    let verify_dev = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &[
            "--calcit-version",
            "0.32.1",
            "--strict",
            "--locked",
            "verify",
        ],
    );
    assert!(
        verify_dev.status.success(),
        "locked verify after dev upgrade failed:\n{}",
        String::from_utf8_lossy(&verify_dev.stderr)
    );
}

#[test]
fn upgrade_explicit_ref_rejects_unknown_package_invalid_ref_and_lock_combo() {
    let dir = TestDir::new("upgrade-explicit-ref-errors");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(&project_dir).expect("create project dir");

    create_remote_repo_with_tags(
        &remotes_dir,
        &work_dir,
        "org",
        "lib-a",
        &[("0.5.0", "{} (:version |0.5.0) (:dependencies $ {})\n")],
    );

    let deps_path = project_dir.join("deps.cirru");
    let lock_path = project_dir.join("caps.lock.cirru");
    fs::write(
        &deps_path,
        "{} (:version |1.0.0) (:calcit-version |0.32.1)\n  :dependencies $ {} (|org/lib-a |0.5.0)\n",
    )
    .expect("write deps.cirru");

    let initial = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--calcit-version", "0.32.1"],
    );
    assert!(initial.status.success());

    let before = snapshot_files(&[deps_path.clone(), lock_path.clone()]);

    // Unknown dependency must fail clearly without modifying files.
    let unknown = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["upgrade", "org/unknown@0.1.0"],
    );
    assert!(!unknown.status.success());
    let unknown_stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        unknown_stderr.contains("package org/unknown not found")
            && unknown_stderr.contains("caps add"),
        "expected clear unknown-package error, got:\n{unknown_stderr}"
    );
    assert_files_unchanged(&before);

    // Duplicate package in arguments must fail clearly.
    let dup = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["upgrade", "org/lib-a@0.5.0", "org/lib-a@0.5.1"],
    );
    assert!(!dup.status.success());
    assert!(String::from_utf8_lossy(&dup.stderr).contains("duplicate package 'org/lib-a'"));
    assert_files_unchanged(&before);

    // Explicit ref cannot be combined with --lock.
    let lock_with_ref = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["upgrade", "--lock", "org/lib-a@0.5.0"],
    );
    assert!(!lock_with_ref.status.success());
    assert!(
        String::from_utf8_lossy(&lock_with_ref.stderr)
            .contains("cannot specify an explicit ref ('@<ref>') together with --lock")
    );
    assert_files_unchanged(&before);

    // Nonexistent remote ref must fail atomically without mutating deps.cirru or caps.lock.cirru.
    let missing_ref = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["upgrade", "org/lib-a@9.9.9"],
    );
    assert!(!missing_ref.status.success());
    assert_files_unchanged(&before);
}

#[test]
fn no_build_skips_build_sh_while_linking_modules_checking_lockfile_and_verifying_wasi_components() {
    use sha2::{Digest as _, Sha256};

    let dir = TestDir::new("no-build");
    let remotes_dir = dir.path().join("remotes");
    let work_dir = dir.path().join("work");
    let modules_dir = dir.path().join("modules");
    let project_dir = dir.path().join("project");
    fs::create_dir_all(project_dir.join("components")).expect("create components dir");
    fs::create_dir_all(project_dir.join("wit")).expect("create wit dir");

    // Create a bare remote repo with a failing build.sh so any attempt to execute it fails.
    let bare_path = remotes_dir.join("org").join("native-lib.git");
    fs::create_dir_all(bare_path.parent().expect("bare parent")).expect("create bare parent");
    assert!(
        Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare_path)
            .output()
            .expect("git init --bare")
            .status
            .success()
    );
    let clone_path = work_dir.join("org-native-lib-work");
    fs::create_dir_all(&clone_path).expect("create work dir");
    assert!(
        run_git(&clone_path, &["init", "-b", "main"])
            .status
            .success()
    );
    assert!(
        run_git(&clone_path, &["config", "user.name", "Caps Tests"])
            .status
            .success()
    );
    assert!(
        run_git(
            &clone_path,
            &["config", "user.email", "caps-tests@example.invalid"]
        )
        .status
        .success()
    );
    assert!(
        run_git(
            &clone_path,
            &[
                "remote",
                "add",
                "origin",
                bare_path.to_str().expect("UTF-8 bare path")
            ]
        )
        .status
        .success()
    );
    fs::write(
        clone_path.join("deps.cirru"),
        "{} (:version |0.1.0) (:dependencies $ {})\n",
    )
    .expect("write remote deps.cirru");
    fs::write(clone_path.join("marker.txt"), "native-lib@0.1.0\n").expect("write marker");
    fs::write(
        clone_path.join("build.sh"),
        "#!/bin/sh\necho 'build.sh must not run under --no-build' >&2\nexit 42\n",
    )
    .expect("write build.sh");
    assert!(run_git(&clone_path, &["add", "."]).status.success());
    assert!(
        run_git(&clone_path, &["commit", "-m", "release 0.1.0"])
            .status
            .success()
    );
    assert!(run_git(&clone_path, &["tag", "0.1.0"]).status.success());
    assert!(
        run_git(&clone_path, &["push", "origin", "--all"])
            .status
            .success()
    );
    assert!(
        run_git(&clone_path, &["push", "origin", "--tags"])
            .status
            .success()
    );

    let valid_bytes = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00, 0x00, 0x00];
    let valid_sha = hex::encode(Sha256::digest(valid_bytes));
    let wasm_path = project_dir.join("components/sample.wasm");
    fs::write(&wasm_path, valid_bytes).expect("write valid component");

    let deps_path = project_dir.join("deps.cirru");
    fs::write(
        &deps_path,
        format!(
            r#"{{}} (:version |1.0.0)
  :calcit-version |>=0.79.0
  :dependencies $ {{}}
    |org/native-lib |0.1.0
  :wasi-components $ {{}}
    |calcit:sample/run@0.1.0 $ {{}}
      :wit |wit/
      :component |components/sample.wasm
      :sha256 |{valid_sha}
      :capabilities $ #{{}} :pure
"#
        ),
    )
    .expect("write deps.cirru");

    // Install with --ci --no-build: skips build.sh, links module, verifies wasi-components, writes lockfile.
    let install = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--ci", "--no-build", "--calcit-version", "0.79.0"],
    );
    assert!(
        install.status.success(),
        "expected --ci --no-build install to succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&install.stdout),
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(
        String::from_utf8_lossy(&install.stderr)
            .contains("skipping native build for org/native-lib@0.1.0"),
        "expected skip notice in stderr, got:\n{}",
        String::from_utf8_lossy(&install.stderr)
    );
    assert_eq!(
        fs::read_to_string(project_dir.join(".calcit/modules/native-lib/marker.txt"))
            .expect("read linked marker"),
        "native-lib@0.1.0\n"
    );
    let lock_content =
        fs::read_to_string(project_dir.join("caps.lock.cirru")).expect("read caps.lock.cirru");
    assert!(
        lock_content.contains("org/native-lib"),
        "expected caps.lock.cirru to record org/native-lib, got:\n{lock_content}"
    );

    // --locked with --no-build checks the lockfile cleanly.
    let locked_install = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &[
            "--ci",
            "--no-build",
            "--locked",
            "--calcit-version",
            "0.79.0",
        ],
    );
    assert!(
        locked_install.status.success(),
        "expected --no-build --locked install to succeed:\n{}",
        String::from_utf8_lossy(&locked_install.stderr)
    );

    // status and verify with --no-build accept source-linked modules and still check wasi-components.
    let status = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &[
            "--no-build",
            "--locked",
            "--calcit-version",
            "0.79.0",
            "status",
        ],
    );
    assert!(
        status.status.success(),
        "expected --no-build status to succeed:\n{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let verify = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &[
            "--no-build",
            "--locked",
            "--calcit-version",
            "0.79.0",
            "verify",
        ],
    );
    assert!(
        verify.status.success(),
        "expected --no-build verify to succeed:\n{}",
        String::from_utf8_lossy(&verify.stderr)
    );

    // CAPS_NO_BUILD=1 env var behaves identically to --no-build.
    let remotes_url = format!("file://{}/", remotes_dir.display());
    let env_install = Command::new(env!("CARGO_BIN_EXE_caps"))
        .current_dir(&project_dir)
        .env("CALCIT_MODULES_DIR", &modules_dir)
        .env("CAPS_NO_BUILD", "1")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", format!("url.{remotes_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", "https://github.com/")
        .env("GIT_CONFIG_KEY_1", format!("url.{remotes_url}.insteadOf"))
        .env("GIT_CONFIG_VALUE_1", "git@github.com:")
        .args(["--ci", "--locked", "--calcit-version", "0.79.0"])
        .output()
        .expect("run caps with CAPS_NO_BUILD=1");
    assert!(
        env_install.status.success(),
        "expected CAPS_NO_BUILD=1 install to succeed:\n{}",
        String::from_utf8_lossy(&env_install.stderr)
    );

    // Corrupted WASI component SHA-256 must still fail under --no-build.
    fs::write(
        &wasm_path,
        [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00, 0xde, 0xad],
    )
    .expect("tamper component");
    let bad_sha = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--ci", "--no-build", "--calcit-version", "0.79.0"],
    );
    assert!(!bad_sha.status.success());
    assert!(
        String::from_utf8_lossy(&bad_sha.stderr).contains("SHA-256 mismatch"),
        "expected SHA-256 mismatch under --no-build, got:\n{}",
        String::from_utf8_lossy(&bad_sha.stderr)
    );

    // Restore valid WASI component; default install without --no-build must still run build.sh and fail.
    fs::write(&wasm_path, valid_bytes).expect("restore valid component");
    let default_install = run_caps_with_remotes(
        &project_dir,
        &modules_dir,
        &remotes_dir,
        &["--ci", "--calcit-version", "0.79.0"],
    );
    assert!(
        !default_install.status.success(),
        "expected default install without --no-build to execute build.sh and fail"
    );
    assert!(
        String::from_utf8_lossy(&default_install.stderr).contains("failed to build module"),
        "expected build failure without --no-build, got:\n{}",
        String::from_utf8_lossy(&default_install.stderr)
    );
}
