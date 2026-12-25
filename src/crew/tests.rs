//! Offline unit and `MockBotRunner` end-to-end tests for the Crew module.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio_util::sync::CancellationToken;

use crate::{
    crew::{
        AcceptanceSpec, ControlDirective, CrewConfig, CrewOrchestrator, CrewRunState,
        CrewStartRequest, CrewStatus, CrewTask, FileLockTable, MockBotRunner, SkillFrontmatter,
        SkillLibrary, TaskDag, TaskStatus, Verdict, default_bot_roster, evaluate_command_result,
        extract_first_balanced_json, is_mutating_shell_command, normalize_rel_path, parse_frontmatter,
        parse_model_turn, path_in_scope, path_in_scope_with_case, run_acceptance, run_shell_command,
    },
    llm::{AgentMode, LlmConfig, LlmProviderKind},
};

use crate::crew::{
    bot::BotRunContext,
    cli_worker::build_cli_argv,
    control::parse_control_directive,
    engine::build_bot_llm_config,
    orchestrator::parse_task_cards_json,
};

#[test]
fn frontmatter_crlf_quotes_block_scalars_and_fallback() {
    let raw = "---\r\nname: \"中文技能\"\r\ndescription: >-\r\n  第一行说明\r\n  第二行补充\r\npaths:\r\n  - src/**\r\n  - \"tests/**\"\r\ntags: [a, \"b\"]\r\n---\r\n# 标题\r\n正文内容\r\n";
    let (fm, body) = parse_frontmatter(raw);
    assert_eq!(fm.name.as_deref(), Some("中文技能"));
    assert_eq!(fm.description.as_deref(), Some("第一行说明 第二行补充"));
    assert_eq!(fm.paths, vec!["src/**", "tests/**"]);
    assert_eq!(fm.tags, vec!["a", "b"]);
    assert!(body.starts_with("# 标题"));

    let raw_literal = "---\nname: lit\ndescription: |\n  line1\n  line2\n---\nbody\n";
    let (fm2, _) = parse_frontmatter(raw_literal);
    assert_eq!(fm2.description.as_deref(), Some("line1\nline2"));

    let broken = "---\nname: broken\n";
    let (fm3, body3) = parse_frontmatter(broken);
    assert_eq!(fm3, SkillFrontmatter::default());
    assert_eq!(body3, broken);

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("my-folder-skill");
    fs::create_dir_all(&dir).unwrap();
    let long_para = "长".repeat(150);
    fs::write(dir.join("SKILL.md"), format!("# 标题\n\n{long_para}\n")).unwrap();
    let lib = SkillLibrary::from_dirs(&[tmp.path().to_path_buf()], false);
    let entry = lib.get("my-folder-skill").expect("folder fallback id");
    assert_eq!(entry.summary.name, "my-folder-skill");
    assert_eq!(entry.summary.description.chars().count(), 120);
}

#[test]
fn skill_library_priority_bundle_and_resource_jail() {
    let tmp = tempfile::tempdir().unwrap();
    let low = tmp.path().join("low");
    let high = tmp.path().join("high");
    for dir in [&low, &high] {
        fs::create_dir_all(dir.join("my-skill")).unwrap();
    }
    fs::write(
        low.join("my-skill/SKILL.md"),
        "---\nname: my-skill\ndescription: low version\n---\nLOW BODY\n",
    )
    .unwrap();
    fs::write(
        high.join("my-skill/SKILL.md"),
        "---\nname: my-skill\ndescription: high version\n---\nHIGH BODY\n",
    )
    .unwrap();
    fs::create_dir_all(high.join("my-skill/playbooks")).unwrap();
    fs::write(high.join("my-skill/playbooks/a.md"), "playbook detail").unwrap();
    fs::write(tmp.path().join("outside.md"), "outside").unwrap();

    fs::create_dir_all(low.join("target/fake")).unwrap();
    fs::write(
        low.join("target/fake/SKILL.md"),
        "---\nname: fake-skill\n---\nfake\n",
    )
    .unwrap();

    let lib = SkillLibrary::from_dirs(&[low, high], true);
    assert_eq!(
        lib.get("my-skill").unwrap().summary.description,
        "high version"
    );
    assert!(lib.get("fake-skill").is_none());
    assert!(lib.get("poteto-mode-core").is_some());
    assert!(!lib.find("HIGH VERSION").is_empty());

    assert_eq!(
        lib.read_skill_resource("my-skill", Some("playbooks/a.md"))
            .unwrap(),
        "playbook detail"
    );
    assert!(lib.read_skill_resource("my-skill", None).is_ok());
    assert!(lib.read_skill_resource("my-skill", Some("../outside.md")).is_err());
    assert!(lib.read_skill_resource("my-skill", Some("../../outside.md")).is_err());
    assert!(lib.read_skill_resource("nonexistent", None).is_err());

    let bundle = lib.skill_prompt_bundle(
        &["mstack-build-tdd".to_owned(), "my-skill".to_owned()],
        "cargo test tdd build",
        1200,
    );
    assert!(bundle.chars().count() <= 1200);
    assert!(bundle.contains("mstack-build-tdd"));
    assert!(bundle.contains("my-skill"));
    assert!(bundle.contains("principle-laziness-protocol"));
}

#[test]
fn discover_real_local_skill_packs() {
    let ws = tempfile::tempdir().unwrap();
    let lib = SkillLibrary::discover(ws.path(), &[], true);

    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);

    let gov_dir = home.as_ref().map(|h| {
        h.join(".config")
            .join("alma")
            .join("skills")
            .join("poteto-engineering-governance")
    });
    if gov_dir.as_ref().is_some_and(|d| d.exists()) {
        assert!(
            lib.get("poteto-engineering-governance").is_some(),
            "should discover poteto-engineering-governance"
        );
        let routing = lib
            .read_skill_resource("poteto-engineering-governance", Some("references/routing.json"))
            .expect("read routing.json");
        let parsed: serde_json::Value = serde_json::from_str(&routing).expect("valid JSON routing");
        assert!(parsed.is_object() || parsed.is_array());
    }

    let mstack_dir = home.as_ref().map(|h| {
        h.join(".config")
            .join("landdive")
            .join("skill-packs")
            .join("mstack")
            .join("skills")
    });
    if mstack_dir.as_ref().is_some_and(|d| d.is_dir()) {
        assert!(lib.get("think").is_some(), "mstack think skill should load");
        assert!(lib.get("verify").is_some(), "mstack verify skill should load");
    }

    let pstack_dir = home.as_ref().map(|h| {
        h.join(".config")
            .join("landdive")
            .join("skill-packs")
            .join("pstack")
            .join("skills")
    });
    if pstack_dir.as_ref().is_some_and(|d| d.is_dir()) {
        assert!(lib.get("poteto-mode").is_some(), "pstack poteto-mode should load");
        assert!(
            lib.get("principle-laziness-protocol").is_some(),
            "pstack laziness principle should load"
        );
    }
}

#[test]
fn path_normalization_scope_and_locks() {
    assert_eq!(
        normalize_rel_path(Path::new("src/./sub/../a.rs")).unwrap(),
        "src/a.rs"
    );
    assert!(normalize_rel_path(Path::new("../outside")).is_err());
    assert!(normalize_rel_path(Path::new("a/../../b")).is_err());
    assert!(normalize_rel_path(Path::new("/etc/passwd")).is_err());

    assert!(path_in_scope_with_case(
        Path::new("src/foo/bar.rs"),
        &[PathBuf::from("src/foo")],
        false
    ));
    assert!(!path_in_scope_with_case(
        Path::new("src/foobar.rs"),
        &[PathBuf::from("src/foo")],
        false
    ));
    assert!(path_in_scope_with_case(
        Path::new("SRC\\Bar.rs"),
        &[PathBuf::from("src/bar.rs")],
        true
    ));
    assert!(!path_in_scope_with_case(
        Path::new("SRC\\Bar.rs"),
        &[PathBuf::from("src/bar.rs")],
        false
    ));
    assert!(!path_in_scope(Path::new("src/a.rs"), &[]));
    assert!(path_in_scope(Path::new("any/a.rs"), &[PathBuf::from(".")]));
    #[cfg(windows)]
    assert!(path_in_scope(Path::new("SRC\\FOO\\a.rs"), &[PathBuf::from("src/foo")]), "windows case-insensitive");

    let locks = FileLockTable::new();
    assert!(locks.try_acquire("t1", &[PathBuf::from("src/core")]));
    assert!(!locks.try_acquire("t2", &[PathBuf::from("src/core/sub")]));
    assert!(locks.try_acquire("t2b", &[PathBuf::from("src/core.rs")]));
    locks.release("t2b");
    assert!(locks.try_acquire("t3", &[PathBuf::from("src/corelib")]));
    assert!(locks.try_acquire("t4", &[PathBuf::from("docs")]));
    assert!(!locks.try_acquire("t5", &[PathBuf::from("docs/guide.md")]));
    assert!(locks.is_held_by("t1", Path::new("src/core/mod.rs")));
    assert!(locks.try_acquire("t1", &[PathBuf::from("src/core")]));
    locks.release("t1");
    assert!(locks.try_acquire("t2", &[PathBuf::from("src/core/sub")]));
}

#[test]
fn task_dag_and_parse_task_cards_validation() {
    let tasks = vec![
        CrewTask {
            id: "a".to_owned(),
            ..Default::default()
        },
        CrewTask {
            id: "b".to_owned(),
            depends_on: vec!["a".to_owned()],
            ..Default::default()
        },
        CrewTask {
            id: "c".to_owned(),
            depends_on: vec!["b".to_owned()],
            ..Default::default()
        },
    ];
    let dag = TaskDag::build(tasks).unwrap();
    let statuses = HashMap::from([
        ("a".to_owned(), TaskStatus::Done),
        ("b".to_owned(), TaskStatus::Pending),
        ("c".to_owned(), TaskStatus::Pending),
    ]);
    assert_eq!(dag.ready_task_ids(&statuses), vec!["b".to_owned()]);

    let cycle = vec![
        CrewTask {
            id: "x".to_owned(),
            depends_on: vec!["y".to_owned()],
            ..Default::default()
        },
        CrewTask {
            id: "y".to_owned(),
            depends_on: vec!["x".to_owned()],
            ..Default::default()
        },
    ];
    assert!(TaskDag::build(cycle).is_err());

    let unknown = vec![CrewTask {
        id: "x".to_owned(),
        depends_on: vec!["ghost".to_owned()],
        ..Default::default()
    }];
    assert!(TaskDag::build(unknown).is_err());

    let parsed = parse_task_cards_json(
        "前言 ```json\n{\"tasks\":[{\"id\":\"t1\",\"goal\":\"g1\"},{\"id\":\"t2\",\"goal\":\"g2\",\"depends_on\":[\"t1\"]}]}\n``` 后记",
        "builder",
    )
    .unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].owner, "builder");
    assert!(parse_task_cards_json("[]", "builder").is_err());
    assert!(parse_task_cards_json("[{\"id\":\"a\"},{\"id\":\"a\"}]", "builder").is_err());
    assert!(parse_task_cards_json("not json at all", "builder").is_err());
}

#[tokio::test]
async fn verdict_and_script_acceptance_executor() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();

    let pass_spec = AcceptanceSpec {
        name: "rustc".to_owned(),
        command: "rustc --version".to_owned(),
        timeout_secs: Some(30),
        min_tests: None,
    };
    let v = run_acceptance(tmp.path(), &pass_spec, 30, &cancel).await;
    assert_eq!(v.verdict, Verdict::Pass, "{v:?}");
    assert_eq!(v.verdict.label_zh(), "通过");

    let fail_spec = AcceptanceSpec {
        name: "bad flag".to_owned(),
        command: "rustc --definitely-bogus-flag-xyz".to_owned(),
        timeout_secs: Some(30),
        min_tests: None,
    };
    let v2 = run_acceptance(tmp.path(), &fail_spec, 30, &cancel).await;
    assert_eq!(v2.verdict, Verdict::Fail, "{v2:?}");

    let danger = AcceptanceSpec {
        name: "push".to_owned(),
        command: "git push origin main".to_owned(),
        timeout_secs: Some(5),
        min_tests: None,
    };
    let v3 = run_acceptance(tmp.path(), &danger, 5, &cancel).await;
    assert_eq!(v3.verdict, Verdict::Blocked);
    assert!(
        run_shell_command(tmp.path(), "git push origin main", 5, &cancel)
            .await
            .is_err()
    );

    let zero = evaluate_command_result(
        "cargo test",
        Some(0),
        false,
        "test result: ok. 0 passed; 0 failed; 0 ignored;",
        "",
        None,
    );
    assert_eq!(zero.verdict, Verdict::NotVerified);
    assert_eq!(zero.passed_tests, Some(0));

    let some = evaluate_command_result(
        "cargo test",
        Some(0),
        false,
        "test result: ok. 7 passed; 0 failed;",
        "",
        Some(2),
    );
    assert_eq!(some.verdict, Verdict::Pass);
    assert_eq!(some.passed_tests, Some(7));

    let timed_out = evaluate_command_result("cargo test", None, true, "", "", None);
    assert_eq!(timed_out.verdict, Verdict::Blocked);

    assert_eq!(Verdict::NotVerified.label_zh(), "待补验");
    assert!(!Verdict::NotVerified.is_pass());
}

#[test]
fn mutating_shell_and_model_json_and_control_directives() {
    for cmd in [
        "echo x > a.txt",
        "echo x >> a.txt",
        "rm -r foo",
        "del file.txt",
        "git commit -m hi",
        "git push origin main",
        "tee out.txt",
    ] {
        assert!(is_mutating_shell_command(cmd), "should flag mutating: {cmd}");
    }
    for cmd in ["cargo test", "rustc --version", "dir", "ls -la", "cargo test 2>&1"] {
        assert!(!is_mutating_shell_command(cmd), "should allow: {cmd}");
    }

    let t1 = parse_model_turn(
        "{\"thought\":\"hi\",\"actions\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}]}",
    )
    .unwrap();
    assert_eq!(t1.actions.len(), 1);
    let t2 = parse_model_turn(
        "好的：\n```json\n{\"thought\":\"含 } 字符串\",\"actions\":[{\"tool\":\"write_file\",\"args\":{\"path\":\"a\",\"content\":\"brace } inside \\\" quote\"}}]}\n```\n完",
    )
    .unwrap();
    assert_eq!(t2.actions[0].tool, "write_file");
    let t3 = parse_model_turn("{\"tool\":\"finish\",\"args\":{\"summary\":\"done\"}}").unwrap();
    assert_eq!(t3.actions[0].tool, "finish");
    assert!(parse_model_turn("totally invalid").is_err());
    assert!(parse_model_turn("{\"thought\":\"no tool\"}").is_err());
    assert!(extract_first_balanced_json("{unclosed").is_err());

    let roster = default_bot_roster();
    assert_eq!(parse_control_directive("暂停", &roster), ControlDirective::Pause);
    assert_eq!(parse_control_directive("/pause now", &roster), ControlDirective::Pause);
    assert_eq!(parse_control_directive("继续", &roster), ControlDirective::Resume);
    assert_eq!(parse_control_directive("全部停止", &roster), ControlDirective::Stop);
    assert_eq!(parse_control_directive("进度", &roster), ControlDirective::Status);
    assert_eq!(
        parse_control_directive("@审查 看下 src/lib.rs", &roster),
        ControlDirective::Targeted {
            bot_id: "reviewer".to_owned(),
            message: "看下 src/lib.rs".to_owned()
        }
    );
    assert_eq!(
        parse_control_directive("@Builder 优先修测试", &roster),
        ControlDirective::Targeted {
            bot_id: "builder".to_owned(),
            message: "优先修测试".to_owned()
        }
    );
    assert_eq!(
        parse_control_directive("@开发", &roster),
        ControlDirective::Targeted {
            bot_id: "builder".to_owned(),
            message: String::new()
        }
    );
    assert_eq!(
        parse_control_directive("转向：先处理兼容性问题", &roster),
        ControlDirective::Steer {
            message: "转向：先处理兼容性问题".to_owned()
        }
    );
}

#[test]
fn cli_worker_argv_construction() {
    let (prog, args) = build_cli_argv(
        crate::crew::BotExecutorKind::CodexCli,
        Path::new("C:/ws"),
        "do work",
        Some("gpt-5.1"),
        true,
    )
    .unwrap();
    assert_eq!(prog, "codex");
    assert!(args.contains(&"exec".to_owned()));
    assert!(args.contains(&"workspace-write".to_owned()));

    let (_, ro_args) = build_cli_argv(
        crate::crew::BotExecutorKind::CodexCli,
        Path::new("C:/ws"),
        "review",
        None,
        false,
    )
    .unwrap();
    assert!(ro_args.contains(&"read-only".to_owned()));

    let (cp, cargs) = build_cli_argv(
        crate::crew::BotExecutorKind::ClaudeCli,
        Path::new("C:/ws"),
        "review",
        None,
        false,
    )
    .unwrap();
    assert_eq!(cp, "claude");
    assert_eq!(cargs.first().map(String::as_str), Some("-p"));
}

fn test_config(workspace: &Path) -> CrewConfig {
    CrewConfig {
        workspace: workspace.to_path_buf(),
        max_parallel_tasks: 1,
        max_retries_per_task: 1,
        max_bot_turns: 8,
        command_timeout_secs: 30,
        require_review: true,
        ..Default::default()
    }
}

fn task_with(id: &str, scope: &[&str], accept_cmds: &[&str]) -> CrewTask {
    CrewTask {
        id: id.to_owned(),
        title: format!("title {id}"),
        goal: format!("goal {id}"),
        write_scope: scope.iter().map(PathBuf::from).collect(),
        requirements: Vec::new(),
        acceptance: accept_cmds
            .iter()
            .map(|c| AcceptanceSpec {
                name: "acc".to_owned(),
                command: c.to_string(),
                timeout_secs: Some(30),
                min_tests: None,
            })
            .collect(),
        boundaries: Vec::new(),
        depends_on: Vec::new(),
        owner: "builder".to_owned(),
    }
}

async fn wait_terminal(orch: &CrewOrchestrator, timeout: Duration) -> CrewStatus {
    let deadline = Instant::now() + timeout;
    loop {
        let s = orch.status();
        if matches!(
            s.state,
            CrewRunState::Completed | CrewRunState::CompletedWithIssues | CrewRunState::Stopped
        ) {
            return s;
        }
        assert!(Instant::now() < deadline, "run did not finish in time: {s:?}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_e2e_done_with_review() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("src_out")).unwrap();
    let mock = Arc::new(MockBotRunner::new());
    mock.push(|ctx, _h| async move {
        assert_eq!(ctx.bot.id, "builder");
        fs::write(ctx.workspace.join("src_out/a.txt"), "hello crew").unwrap();
        Ok(crate::crew::BotRunReport {
            summary: "已写入 src_out/a.txt".to_owned(),
            restatement: Some("目标复述：在 src_out 内写 a.txt".to_owned()),
            files_changed: vec!["src_out/a.txt".to_owned()],
            ..Default::default()
        })
    });
    mock.push(|ctx, _h| async move {
        assert_eq!(ctx.bot.id, "reviewer");
        assert!(ctx.task.write_scope.is_empty(), "reviewer must be read-only");
        Ok(crate::crew::BotRunReport {
            summary: "审查完毕：\n```json\n{\"approve\": true, \"issues\": [], \"summary\": \"LGTM\"}\n```"
                .to_owned(),
            ..Default::default()
        })
    });

    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), test_config(tmp.path()), mock)
        .unwrap();
    let mut events = orch.subscribe();
    let task = task_with("t1", &["src_out"], &["rustc --version"]);
    orch.start(CrewStartRequest {
        goal: "写一个文件".to_owned(),
        tasks: vec![task],
    })
    .unwrap();

    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    assert_eq!(status.state, CrewRunState::Completed, "{status:?}");
    assert_eq!(status.tasks[0].status, TaskStatus::Done);
    assert_eq!(status.tasks[0].attempt, 1);
    assert_eq!(status.tasks[0].last_verdict, Some(Verdict::Pass));
    assert_eq!(
        status.restatement.as_deref(),
        Some("目标复述：在 src_out 内写 a.txt")
    );
    assert!(status.recent_events.iter().any(|e| e.kind == "verdict"));
    let _ = events.try_recv();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_e2e_out_of_scope_write_caught() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("src_out")).unwrap();
    let mock = Arc::new(MockBotRunner::new());
    for _ in 0..2 {
        mock.push(|ctx, _h| async move {
            fs::write(ctx.workspace.join("src_out/a.txt"), "in scope").unwrap();
            fs::write(ctx.workspace.join("outside_leak.txt"), "bad").unwrap();
            Ok(crate::crew::BotRunReport {
                summary: "done".to_owned(),
                ..Default::default()
            })
        });
    }
    let mut cfg = test_config(tmp.path());
    cfg.max_retries_per_task = 1;
    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), cfg, mock).unwrap();
    let task = task_with("t1", &["src_out"], &["rustc --version"]);
    orch.start(CrewStartRequest {
        goal: "越界测试".to_owned(),
        tasks: vec![task],
    })
    .unwrap();

    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    assert_ne!(status.state, CrewRunState::Completed);
    assert_eq!(status.tasks[0].status, TaskStatus::Failed);
    assert_eq!(status.tasks[0].attempt, 2);
    let notes = status.tasks[0].notes.join("\n");
    assert!(notes.contains("outside_leak.txt"), "notes: {notes}");
    assert!(tmp.path().join("outside_leak.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_e2e_acceptance_fail_retries_then_failed() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockBotRunner::new());
    let calls = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        let calls = calls.clone();
        mock.push(move |_ctx, _h| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(crate::crew::BotRunReport {
                    summary: "tried".to_owned(),
                    ..Default::default()
                })
            }
        });
    }
    let mut cfg = test_config(tmp.path());
    cfg.max_retries_per_task = 1;
    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), cfg, mock).unwrap();
    let task = task_with("t1", &["src_out"], &["rustc --definitely-bogus-flag-xyz"]);
    orch.start(CrewStartRequest {
        goal: "验收失败测试".to_owned(),
        tasks: vec![task],
    })
    .unwrap();

    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    assert_eq!(status.tasks[0].status, TaskStatus::Failed, "{status:?}");
    assert_ne!(status.state, CrewRunState::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(status.tasks[0].last_verdict, Some(Verdict::Fail));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_e2e_no_acceptance_is_unverified() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockBotRunner::new());
    mock.push(|_ctx, _h| async {
        Ok(crate::crew::BotRunReport {
            summary: "did something".to_owned(),
            ..Default::default()
        })
    });
    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), test_config(tmp.path()), mock)
        .unwrap();
    let task = task_with("t1", &["src_out"], &[]);
    orch.start(CrewStartRequest {
        goal: "无验收测试".to_owned(),
        tasks: vec![task],
    })
    .unwrap();

    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    assert_eq!(status.tasks[0].status, TaskStatus::Unverified);
    assert_eq!(status.tasks[0].last_verdict, Some(Verdict::NotVerified));
    assert_eq!(status.state, CrewRunState::CompletedWithIssues);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_e2e_failed_dependency_blocks_successor() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockBotRunner::new());
    mock.push(|_ctx, _h| async {
        Ok(crate::crew::BotRunReport {
            summary: "a".to_owned(),
            ..Default::default()
        })
    });
    let t1 = task_with("t1", &[], &["rustc --definitely-bogus-flag-xyz"]);
    let mut t2 = task_with("t2", &[], &["rustc --version"]);
    t2.depends_on = vec!["t1".to_owned()];

    let mut cfg = test_config(tmp.path());
    cfg.max_retries_per_task = 0;
    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), cfg, mock).unwrap();
    orch.start(CrewStartRequest {
        goal: "依赖阻塞".to_owned(),
        tasks: vec![t1, t2],
    })
    .unwrap();
    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    assert_eq!(status.tasks[0].status, TaskStatus::Failed);
    assert_eq!(status.tasks[1].status, TaskStatus::Blocked);
    assert_eq!(status.state, CrewRunState::CompletedWithIssues);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn goal_mode_planner_fallback_and_success() {
    // 1. Fallback: empty Mock queue returns default summary "" -> not JSON -> honest Unverified.
    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockBotRunner::new());
    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), test_config(tmp.path()), mock)
        .unwrap();
    orch.start(CrewStartRequest {
        goal: "帮我重构模块但 planner 不可用".to_owned(),
        tasks: Vec::new(),
    })
    .unwrap();
    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    assert_eq!(status.tasks[0].status, TaskStatus::Unverified);
    assert_eq!(status.state, CrewRunState::CompletedWithIssues);
    assert!(status.recent_events.iter().any(|e| e.kind == "planner_fallback"));

    // 2. Planner success: planner returns JSON array, then builder + reviewer run on the DAG.
    let tmp2 = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp2.path().join("src_out")).unwrap();
    let mock2 = Arc::new(MockBotRunner::new());
    mock2.push(|ctx, _h| async move {
        assert_eq!(ctx.bot.id, "planner");
        Ok(crate::crew::BotRunReport {
            summary: "```json\n[{\"id\":\"p1\",\"title\":\"写a\",\"goal\":\"写a\",\"write_scope\":[\"src_out\"],\"acceptance\":[{\"name\":\"v\",\"command\":\"rustc --version\"}]}]\n```"
                .to_owned(),
            restatement: Some("复述：只写 src_out/a.txt".to_owned()),
            ..Default::default()
        })
    });
    mock2.push(|ctx, _h| async move {
        assert_eq!(ctx.task.id, "p1");
        fs::write(ctx.workspace.join("src_out/a.txt"), "from planner").unwrap();
        Ok(crate::crew::BotRunReport {
            summary: "built".to_owned(),
            ..Default::default()
        })
    });
    mock2.push(|_ctx, _h| async {
        Ok(crate::crew::BotRunReport {
            summary: "{\"approve\":true,\"issues\":[],\"summary\":\"ok\"}".to_owned(),
            ..Default::default()
        })
    });
    let orch2 = CrewOrchestrator::with_runner(LlmConfig::default(), test_config(tmp2.path()), mock2)
        .unwrap();
    orch2
        .start(CrewStartRequest {
            goal: "写一个文件".to_owned(),
            tasks: Vec::new(),
        })
        .unwrap();
    let status2 = wait_terminal(&orch2, Duration::from_secs(10)).await;
    assert_eq!(status2.state, CrewRunState::Completed, "{status2:?}");
    assert_eq!(status2.tasks.len(), 1);
    assert_eq!(status2.tasks[0].status, TaskStatus::Done);
    assert_eq!(status2.restatement.as_deref(), Some("复述：只写 src_out/a.txt"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reviewer_non_json_marks_unverified_not_done() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockBotRunner::new());
    mock.push(|_ctx, _h| async { Ok(crate::crew::BotRunReport::default()) });
    mock.push(|_ctx, _h| async {
        Ok(crate::crew::BotRunReport {
            summary: "我觉得代码挺好的，但不能给出结构化结论".to_owned(),
            ..Default::default()
        })
    });
    let mut cfg = test_config(tmp.path());
    cfg.max_retries_per_task = 0;
    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), cfg, mock).unwrap();
    orch.start(CrewStartRequest {
        goal: "审查格式异常".to_owned(),
        tasks: vec![task_with("t1", &["src_out"], &["rustc --version"])],
    })
    .unwrap();
    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    assert_eq!(status.tasks[0].status, TaskStatus::Unverified);
    assert_ne!(status.state, CrewRunState::Completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_e2e_pause_steer_resume_and_targeted_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("src_out")).unwrap();
    let mock = Arc::new(MockBotRunner::new());
    let ticks = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));

    let ticks_c = ticks.clone();
    let seen_c = seen.clone();
    mock.push(move |_ctx, handle| {
        let ticks_c = ticks_c.clone();
        let seen_c = seen_c.clone();
        async move {
            for _ in 0..200 {
                if !handle.wait_if_paused().await {
                    return Ok(crate::crew::BotRunReport {
                        stopped: true,
                        ..Default::default()
                    });
                }
                for msg in handle.drain_steering("builder") {
                    seen_c.lock().unwrap().push(msg);
                }
                let t = ticks_c.fetch_add(1, Ordering::SeqCst) + 1;
                if t >= 45 {
                    break;
                }
                let cancel_tok = handle.cancel_token();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                    _ = cancel_tok.cancelled() => {
                        return Ok(crate::crew::BotRunReport {
                            stopped: true,
                            ..Default::default()
                        });
                    }
                }
            }
            Ok(crate::crew::BotRunReport {
                summary: "builder finished".to_owned(),
                ..Default::default()
            })
        }
    });

    let mut cfg = test_config(tmp.path());
    cfg.require_review = false;
    cfg.max_retries_per_task = 0;
    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), cfg, mock).unwrap();
    orch.start(CrewStartRequest {
        goal: "实时控制测试".to_owned(),
        tasks: vec![task_with("t1", &["src_out"], &["rustc --version"])],
    })
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while ticks.load(Ordering::SeqCst) < 5 {
        assert!(Instant::now() < deadline, "bot did not start ticking");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    orch.steer("暂停").unwrap();
    assert_eq!(orch.status().state, CrewRunState::Paused);
    let paused_ticks = ticks.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        ticks.load(Ordering::SeqCst),
        paused_ticks,
        "bot must not advance while paused"
    );

    orch.steer("转向：优先处理A").unwrap();
    orch.steer("@builder 定向指令").unwrap();
    orch.steer("进度").unwrap();
    assert_eq!(orch.status().state, CrewRunState::Paused);
    assert!(orch.status().recent_events.iter().any(|e| e.kind == "status"));

    // Steering the same orchestrator while paused rejects a concurrent start.
    assert!(orch.start(CrewStartRequest::default()).is_err());

    orch.steer("继续").unwrap();
    assert_eq!(orch.status().state, CrewRunState::Running);

    let status = wait_terminal(&orch, Duration::from_secs(8)).await;
    assert_eq!(status.tasks[0].status, TaskStatus::Done, "{status:?}");
    assert_eq!(status.state, CrewRunState::Completed);
    let msgs = seen.lock().unwrap().join("\n");
    assert!(msgs.contains("转向：优先处理A"), "seen steers: {msgs}");
    assert!(msgs.contains("定向指令"), "seen steers: {msgs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_e2e_stop_terminates_long_run_within_3s() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockBotRunner::new());
    mock.push(|_ctx, handle| async move {
        for _ in 0..2000 {
            if handle.is_stopped() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(crate::crew::BotRunReport {
            summary: "should never reach completion naturally".to_owned(),
            ..Default::default()
        })
    });

    let orch = CrewOrchestrator::with_runner(LlmConfig::default(), test_config(tmp.path()), mock)
        .unwrap();
    orch.start(CrewStartRequest {
        goal: "长跑急停测试".to_owned(),
        tasks: vec![task_with("t1", &[], &["rustc --version"])],
    })
    .unwrap();

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(orch.status().state, CrewRunState::Running);
    assert!(orch.start(CrewStartRequest::default()).is_err());

    let start = Instant::now();
    orch.steer("急停").unwrap();
    assert_eq!(orch.status().state, CrewRunState::Stopped);
    let status = wait_terminal(&orch, Duration::from_secs(3)).await;
    assert_eq!(status.state, CrewRunState::Stopped);
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(status.tasks.iter().all(|t| t.status == TaskStatus::Cancelled));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_never_leak_into_status_or_provider_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let secret = "sk-test-private-credential-abcdef123456";
    let base_llm = LlmConfig {
        api_key: secret.to_owned(),
        ..Default::default()
    };

    let mock = Arc::new(MockBotRunner::new());
    let orch = CrewOrchestrator::with_runner(base_llm.clone(), test_config(tmp.path()), mock).unwrap();
    orch.start(CrewStartRequest {
        goal: "无验收只读检查".to_owned(),
        tasks: vec![task_with("t1", &[], &[])],
    })
    .unwrap();
    let status = wait_terminal(&orch, Duration::from_secs(10)).await;
    let serialized = serde_json::to_string(&status).unwrap();
    assert!(!serialized.contains(secret));

    // Realtime-only provider rejected with a clear Chinese error before any HTTP request.
    let live_cfg = LlmConfig {
        provider: LlmProviderKind::GeminiLive,
        ..base_llm
    };
    let ws = tmp.path().to_path_buf();
    let (bot, task, locks, skills) = (
        default_bot_roster().into_iter().next().unwrap(),
        CrewTask::from_goal("test"),
        std::sync::Arc::new(FileLockTable::new()),
        orch.skill_library(),
    );
    let ctx = BotRunContext {
        bot,
        task,
        workspace: ws,
        mode: AgentMode::Drive,
        base_llm: live_cfg,
        skill_bundle: String::new(),
        initial_prompt: String::new(),
        max_turns: 4,
        command_timeout_secs: 30,
        skill_library: skills,
        locks,
    };
    let err = build_bot_llm_config(&ctx).unwrap_err().to_string();
    assert!(err.contains("聊天型模型"), "{err}");
    assert!(!err.contains(secret));

    // Global slot can store and clone a handle without holding lock across await.
    {
        let mut guard = crate::crew::global_slot().lock().unwrap();
        *guard = Some(orch.clone());
    }
    let handle_clone = { crate::crew::global_slot().lock().unwrap().clone() };
    assert!(handle_clone.is_some());
    assert!(!crate::crew::default_bot_roster().is_empty());
}

