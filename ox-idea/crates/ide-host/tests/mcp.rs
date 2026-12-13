use ide_core::{CancellationToken, ChangeSet, Diagnostic, IdeEvent, Pos, Range, Severity, TextChange};
use ide_host::mcp::{FileProblems, FocusedEditor, Registry};
use ide_host::{Host, HostConfig};
use ide_mcp::ToolRegistry;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Harness {
    host: Arc<Host>,
    root: PathBuf,
    tmp: tempfile::TempDir,
    events: Arc<std::sync::Mutex<Vec<IdeEvent>>>,
}
impl Harness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "old text\nneedle needle\n").unwrap();
        std::fs::write(root.join("src/b.txt"), "needle\n").unwrap();
        std::fs::create_dir_all(root.join("ignored")).unwrap();
        std::fs::write(root.join("ignored/a.txt"), "needle\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let host = Arc::new(Host::new(HostConfig {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            local_data_dir: tmp.path().join("local"),
            languages: Arc::new(ide_language::LanguageRegistry::load(None).unwrap()),
            syntax: Arc::default(),
            sink_for: Box::new(move |_| {
                let events = sink.clone();
                Arc::new(move |e| events.lock().unwrap().push(e))
            }),
            owner: |w| w,
            runtime: tokio::runtime::Handle::current(),
            project_environment: false,
        }));
        host.open_project("main", &root).unwrap();
        Self { host, root, tmp, events }
    }
    async fn trust(&self) {
        self.host.set_project_trust(&self.root, true, false).await.unwrap();
    }
    async fn error(&self, name: &str, args: Value) -> String {
        let (host, root, name) = (self.host.clone(), self.root.clone(), name.to_owned());
        let e = tokio::task::spawn_blocking(move || {
            Registry::new(host).call(&root, &name, &args.to_string(), CancellationToken::new())
        })
        .await
        .unwrap()
        .unwrap_err();
        match e {
            ide_mcp::ToolCallError::Failed(e) | ide_mcp::ToolCallError::UnknownTool(e) => e,
        }
    }
    async fn request(&self) -> u32 {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(id) = self.events.lock().unwrap().iter().rev().find_map(|e| match e {
                    IdeEvent::McpRequest { id, .. } => Some(*id),
                    _ => None,
                }) {
                    return id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
    async fn call(&self, name: &str, args: Value) -> String {
        let (host, root, name) = (self.host.clone(), self.root.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || {
            Registry::new(host).call(&root, &name, &args.to_string(), CancellationToken::new())
        })
        .await
        .unwrap()
        .unwrap()
    }
    async fn json(&self, name: &str, args: Value) -> Value {
        serde_json::from_str(&self.call(name, args).await).unwrap()
    }
    /// Calls a tool and returns its output or error message — indifferent to which one.
    async fn outcome(&self, name: &str, args: Value) -> Result<String, String> {
        let (host, root, name) = (self.host.clone(), self.root.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || {
            Registry::new(host).call(&root, &name, &args.to_string(), CancellationToken::new())
        })
        .await
        .unwrap()
        .map_err(|e| match e {
            ide_mcp::ToolCallError::Failed(e) | ide_mcp::ToolCallError::UnknownTool(e) => e,
        })
    }
    /// Calls a tool that asks for confirmation, approving the request.
    async fn confirmed(&self, name: &str, args: Value) -> Value {
        self.events.lock().unwrap().clear(); // stale requests would be answered instead
        let call = self.json(name, args);
        let allow = async {
            let id = self.request().await;
            self.host.mcp_requests.answer("main", id, true, None, false).unwrap();
        };
        let (result, ()) = tokio::join!(call, allow);
        result
    }
    /// Calls a tool that asks for confirmation, denying the request.
    async fn denied(&self, name: &str, args: Value) -> String {
        self.events.lock().unwrap().clear();
        let call = self.error(name, args);
        let deny = async {
            let id = self.request().await;
            self.host.mcp_requests.answer("main", id, false, None, false).unwrap();
        };
        let (error, ()) = tokio::join!(call, deny);
        error
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.host.close_project("main");
        self.host.close_project("second");
    }
}

/// Answers the next pending request of the "main" window.
async fn answer_next(h: &Harness, allow: bool, remember: bool) {
    let id = h.request().await;
    h.host.mcp_requests.answer("main", id, allow, None, remember).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_unsaved_text_and_searches_the_overlay_with_a_limit() {
    let h = Harness::new();
    let p = h.host.project("main").unwrap();
    let doc = p.documents.open(&h.root.join("src/a.txt")).unwrap();
    p.documents
        .edit(
            doc.id,
            doc.version,
            ChangeSet { changes: vec![TextChange { from: 0, to: 3, insert: "fresh needle".into() }] },
        )
        .unwrap();
    assert_eq!(
        h.call("read_file", json!({"file_path":"src/a.txt","offset":1,"limit":5})).await,
        "L1: fresh needle text\nL2: needle needle\nL3: "
    );
    let found = h.json("search_text", json!({"q":"needle","limit":2})).await;
    assert_eq!(found["items"].as_array().unwrap().len(), 2);
    assert_eq!(found["more"], true);
    let all = h.json("search_text", json!({"q":"fresh","limit":20})).await;
    assert_eq!(all["items"][0]["filePath"], "src/a.txt");
    let all = h.json("search_text", json!({"q":"needle","limit":20})).await;
    assert!(all["items"].as_array().unwrap().iter().all(|v| !v["filePath"].as_str().unwrap().contains("ignored")));
    let files = h.json("search_file", json!({"q":"*.txt","paths":["src/**"]})).await;
    assert_eq!(files["items"], json!([{"filePath":"src/a.txt"},{"filePath":"src/b.txt"}]));
    let regex = h.json("search_regex", json!({"q":"fresh\\s+needle"})).await;
    assert_eq!(regex["items"][0]["startColumn"], 1);
    assert_eq!(std::fs::read_to_string(h.root.join("src/a.txt")).unwrap(), "old text\nneedle needle\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn window_reports_supply_editor_selection_and_problems_then_disappear_on_close() {
    let h = Harness::new();
    let path = h.root.join("src/a.txt");
    h.host.mcp_reports.set_open_editors("main", vec![path.clone()]);
    h.host.mcp_reports.set_focused_editor(
        "main",
        Some(FocusedEditor {
            path: path.clone().into(),
            selection: Range::new(Pos::new(1, 2), Pos::new(1, 4)),
            selected_text: "ed".into(),
        }),
        true,
    );
    let d = Diagnostic {
        range: Range::point(Pos::new(1, 2)),
        severity: Severity::Warning,
        message: "reported warning".into(),
        source: Some("inspection".into()),
        code: None,
        unnecessary: false,
        deprecated: false,
        server: None,
    };
    h.host.mcp_reports.report_problems("main", true, vec![FileProblems { path: path.clone().into(), items: vec![d] }]);
    assert_eq!(h.json("get_all_open_file_paths", json!({})).await["openFiles"], json!(["src/a.txt"]));
    let focused = h.json("get_current_file", json!({})).await;
    assert_eq!(focused["selectedText"], "ed");
    assert_eq!(focused["selection"]["startColumn"], 3);
    let problems = h.json("get_file_problems", json!({"filePath":"src/a.txt","errorsOnly":false})).await;
    assert_eq!(problems["errors"][0]["description"], "reported warning");
    assert_eq!(h.json("get_project_problems", json!({})).await["files"].as_array().unwrap().len(), 1);
    h.host.close_project("main");
    h.host.open_project("main", &h.root).unwrap();
    assert_eq!(h.json("get_all_open_file_paths", json!({})).await["openFiles"], json!([]));
    assert_eq!(h.json("get_current_file", json!({})).await, json!({}));
    assert_eq!(h.json("get_project_problems", json!({})).await["files"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn restricted_projects_have_only_read_tools_and_remote_projects_explain_the_limitation() {
    let h = Harness::new();
    assert!(!h.host.project("main").unwrap().is_trusted());
    let registry = Registry::new(h.host.clone());
    assert!(registry.tools(&h.root).unwrap().iter().all(|t| t.read_only && !t.destructive));
    assert!(!h.host.global_settings.effective().mcp_server.enabled);
    h.host.mcp_reports.set_remote("remote", PathBuf::from("/remote/project"));
    assert_eq!(registry.tools(Path::new("/remote/project")).unwrap_err(), "not supported for remote projects yet");
    h.host.close_project_detached("remote");
    assert!(!registry.projects().contains(&PathBuf::from("/remote/project")));
}

#[tokio::test(flavor = "multi_thread")]
async fn project_path_argument_routes_to_another_open_project() {
    let h = Harness::new();
    let second = h.tmp.path().join("second");
    std::fs::create_dir_all(second.join("nested")).unwrap();
    std::fs::write(second.join("unique.txt"), "second project").unwrap();
    h.host.open_project("second", &second).unwrap();
    let discovery = ide_mcp::discovery_path(h.tmp.path());
    let _server = ide_mcp::McpServer::start(
        Arc::new(Registry::new(h.host.clone())),
        Some(discovery.clone()),
        &tokio::runtime::Handle::current(),
    )
    .unwrap();
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_file","arguments":{
        "projectPath":second.join("nested"),"file_path":"unique.txt"}}});
    let input = format!("{request}\n");
    let mut output = Vec::new();
    ide_mcp::stdio::bridge(&discovery, &h.root, input.as_bytes(), &mut output).await.unwrap();
    let reply: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], "L1: second project");
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_file_replaces_exact_text_and_reports_post_edit_problems() {
    let h = Harness::new();
    h.trust().await;
    let output = h
        .call(
            "edit_file",
            json!({"pathInProject":"src/a.txt","oldString":"old text","newString":"new content"}),
        )
        .await;
    assert!(output.contains("Post-edit analysis"), "{output}");
    assert_eq!(std::fs::read_to_string(h.root.join("src/a.txt")).unwrap(), "new content\nneedle needle\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_file_patches_unsaved_buffer_in_place_and_leaves_it_unsaved() {
    let h = Harness::new();
    h.trust().await;
    let p = h.host.project("main").unwrap();
    let path = h.root.join("src/a.txt");
    let doc = p.documents.open(&path).unwrap();
    p.documents
        .edit(doc.id, doc.version, ChangeSet { changes: vec![TextChange { from: 0, to: 3, insert: "unsaved".into() }] })
        .unwrap();
    let output = h
        .call(
            "edit_file",
            json!({"pathInProject":"src/a.txt","oldString":"unsaved text","newString":"agent text"}),
        )
        .await;
    assert!(output.contains("unsaved editor buffer"), "{output}");
    assert_eq!(p.documents.text_snapshot(doc.id).unwrap().text, "agent text\nneedle needle\n");
    assert!(p.documents.is_dirty(doc.id).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old text\nneedle needle\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_file_rejects_ambiguous_or_missing_old_string_without_touching_disk() {
    let h = Harness::new();
    h.trust().await;
    let before = std::fs::read_to_string(h.root.join("src/a.txt")).unwrap();
    let error = h
        .error(
            "edit_file",
            json!({"pathInProject":"src/a.txt","oldString":"needle","newString":"pin"}),
        )
        .await;
    assert!(error.contains("2 times") && error.contains("replaceAll"), "{error}");
    let error = h
        .error(
            "edit_file",
            json!({"pathInProject":"src/a.txt","oldString":"missing","newString":"pin"}),
        )
        .await;
    assert!(error.contains("not found"), "{error}");
    assert_eq!(std::fs::read_to_string(h.root.join("src/a.txt")).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_file_replace_all_rewrites_every_occurrence() {
    let h = Harness::new();
    h.trust().await;
    h.call(
        "edit_file",
        json!({"pathInProject":"src/a.txt","oldString":"needle","newString":"pin","replaceAll":true}),
    )
    .await;
    assert_eq!(std::fs::read_to_string(h.root.join("src/a.txt")).unwrap(), "old text\npin pin\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn mutations_preserve_unsaved_text_and_reject_metadata_and_escapes() {
    let h = Harness::new();
    h.trust().await;
    let p = h.host.project("main").unwrap();
    let path = h.root.join("src/a.txt");
    let doc = p.documents.open(&path).unwrap();
    p.documents
        .edit(doc.id, doc.version, ChangeSet { changes: vec![TextChange { from: 0, to: 3, insert: "unsaved".into() }] })
        .unwrap();
    let output = h.call("apply_patch", json!({"input":"*** Begin Patch\n*** Update File: src/a.txt\n@@\n-unsaved text\n+agent text\n*** End Patch"})).await;
    assert!(output.starts_with("1 out of 1"), "{output}");
    assert_eq!(p.documents.text_snapshot(doc.id).unwrap().text, "agent text\nneedle needle\n");
    assert!(p.documents.is_dirty(doc.id).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old text\nneedle needle\n");
    assert!(
        h.events.lock().unwrap().iter().any(|e| matches!(e, IdeEvent::DocPatched { doc: id, .. } if *id == doc.id))
    );
    let edit_id = h
        .events
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|event| match event {
            IdeEvent::WorkspaceEditApplied { id, .. } => Some(*id),
            _ => None,
        })
        .unwrap();
    p.documents.undo_workspace_edit(edit_id).unwrap();
    assert_eq!(p.documents.text_snapshot(doc.id).unwrap().text, "unsaved text\nneedle needle\n");
    p.documents.redo_workspace_edit(edit_id).unwrap();
    assert_eq!(p.documents.text_snapshot(doc.id).unwrap().text, "agent text\nneedle needle\n");
    h.call("create_new_file", json!({"pathInProject":"new/deep.txt","text":"hello\r\n"})).await;
    // A new file gets the platform's default line separator.
    let expected = if cfg!(windows) { "hello\r\n" } else { "hello\n" };
    assert_eq!(std::fs::read_to_string(h.root.join("new/deep.txt")).unwrap(), expected);
    h.call("create_new_file", json!({"pathInProject":"src/a.txt","text":"buffer only","overwrite":true})).await;
    assert_eq!(p.documents.text_snapshot(doc.id).unwrap().text, "buffer only");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "old text\nneedle needle\n");
    for path in [".git/config", "nested/.git/HEAD", "../escape.txt"] {
        let e = h.error("create_new_file", json!({"pathInProject":path,"text":"no"})).await;
        assert!(e.contains("VCS metadata") || e.contains("outside"), "{path}: {e}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(h.tmp.path(), h.root.join("escape")).unwrap();
        assert!(h.error("create_new_file", json!({"pathInProject":"escape/outside.txt"})).await.contains("outside"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn execution_requires_a_window_and_denial_never_runs_a_build() {
    let h = Harness::new();
    h.trust().await;
    assert!(h.error("build_project", json!({})).await.contains("no project window"));
    h.host.mcp_requests.set_ready("main", true);
    let denied = h.error("build_project", json!({}));
    let answer = async {
        let id = h.request().await;
        assert!(h.host.mcp_requests.answer("other", id, true, None, false).is_err());
        h.host.mcp_requests.answer("main", id, false, None, false).unwrap();
    };
    let (error, ()) = tokio::join!(denied, answer);
    assert!(error.contains("denied by the user"), "{error}");
    assert!(h.host.processes.list().is_empty());
    assert!(h.events.lock().unwrap().iter().any(|e| matches!(e, IdeEvent::McpRequestClosed { .. })));
    h.events.lock().unwrap().clear();
    let closed = h.error("build_project", json!({}));
    let close = async {
        h.request().await;
        h.host.mcp_requests.forget_window("main");
    };
    let (error, ()) = tokio::join!(closed, close);
    assert!(error.contains("window closed"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn remembered_approval_skips_further_dialogs_until_the_window_closes() {
    let h = Harness::new();
    h.trust().await;
    h.host.mcp_requests.set_ready("main", true);
    h.events.lock().unwrap().clear();

    // A denial never sticks, even when the answer carries remember=true.
    let denied = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(h.outcome("build_project", json!({})), answer_next(&h, false, true))
    })
    .await
    .unwrap()
    .0;
    let error = denied.expect_err("a denial must fail the call");
    assert!(error.contains("denied by the user"), "{error}");

    // The dialog is back on the next call; approve without remembering. The call
    // then runs to the same outcome every time: no build system in the scratch project.
    h.events.lock().unwrap().clear();
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(h.outcome("build_project", json!({})), answer_next(&h, true, false))
    })
    .await
    .unwrap()
    .0;

    // Approve with "always allow": from now on no dialog is emitted.
    h.events.lock().unwrap().clear();
    let second = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(h.outcome("build_project", json!({})), answer_next(&h, true, true))
    })
    .await
    .unwrap()
    .0;
    assert_eq!(second, first);
    h.events.lock().unwrap().clear();
    let third = tokio::time::timeout(std::time::Duration::from_secs(10), h.outcome("build_project", json!({})))
        .await
        .expect("a remembered tool must not wait for a dialog");
    assert_eq!(third, first);
    assert!(
        !h.events.lock().unwrap().iter().any(|e| matches!(e, IdeEvent::McpRequest { .. })),
        "no dialog may be emitted for a remembered tool"
    );

    // Closing the window forgets the remembered approval: the dialog is back.
    h.host.mcp_requests.forget_window("main");
    h.host.mcp_requests.set_ready("main", true);
    h.events.lock().unwrap().clear();
    let again = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(h.outcome("build_project", json!({})), answer_next(&h, true, true))
    })
    .await
    .expect("the dialog must reappear after the window closes")
    .0;
    assert_eq!(again, first);
}

#[tokio::test(flavor = "multi_thread")]
async fn git_status_and_diff_on_a_temporary_repository() {
    let h = Harness::new();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").current_dir(&h.root).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init"]);
    git(&["add", "."]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-m", "Initial"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let helper = h.tmp.path().join("fsmonitor");
        std::fs::write(&helper, format!("#!/bin/sh\ntouch '{}'\n", h.tmp.path().join("executed").display())).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&["config", "core.fsmonitor", helper.to_str().unwrap()]);
    }
    std::fs::write(h.root.join("src/a.txt"), "changed\n").unwrap();
    let status = h.json("git_status", json!({"repositoryPathRelativeToProject":"."})).await;
    assert_eq!(status["repositories"][0]["unstagedCount"], 1);
    assert!(h.call("git_diff", json!({"filePath":"src/a.txt"})).await.contains("+changed"));
    assert!(h.call("git_diff", json!({})).await.contains("src/a.txt"));
    assert!(h.call("git_diff", json!({"staged":true})).await.is_empty());
    assert!(!h.tmp.path().join("executed").exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn reformat_uses_the_formatter_chain_and_preserves_a_dirty_buffer() {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new();
    h.trust().await;
    std::fs::create_dir_all(h.root.join("vendor/bin")).unwrap();
    std::fs::write(h.root.join("vendor/bin/php-cs-fixer"), "").unwrap();
    std::fs::write(h.root.join(".php-cs-fixer.dist.php"), "<?php").unwrap();
    let php = h.root.join("fake-php");
    std::fs::write(&php, "#!/bin/sh\nfor last; do :; done\nsed 's/  echo/    echo/' \"$last\" > \"$last.new\" && mv \"$last.new\" \"$last\"\n").unwrap();
    std::fs::set_permissions(&php, std::fs::Permissions::from_mode(0o755)).unwrap();
    let p = h.host.project("main").unwrap();
    p.settings.set(ide_workspace::SettingsScope::Project, "languages.php.interpreter", json!(php)).unwrap();
    let path = h.root.join("src/Example.php");
    std::fs::write(&path, "<?php\n  echo 1;\n").unwrap();
    let doc = p.documents.open(&path).unwrap();
    p.documents
        .edit(doc.id, doc.version, ChangeSet { changes: vec![TextChange { from: 13, to: 14, insert: "2".into() }] })
        .unwrap();
    let before = p.documents.text_snapshot(doc.id).unwrap().text;
    let diff = h.call("reformat_file", json!({"files":["src/Example.php"]})).await;
    assert!(diff.contains("+    echo"), "{diff}");
    assert_eq!(p.documents.text_snapshot(doc.id).unwrap().text, before.replace("  echo", "    echo"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "<?php\n  echo 1;\n");
    assert!(p.documents.is_dirty(doc.id).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_reports_output_exit_code_and_requires_confirmation() {
    let h = Harness::new();
    h.trust().await;
    let config = ide_run::RunConfig {
        id: "test".into(),
        name: "MCP test".into(),
        kind: "shell".into(),
        command: if cfg!(windows) { "echo captured-output& exit 7" } else { "echo captured-output; exit 7" }.into(),
        args: vec![],
        cwd: None,
        env: Default::default(),
        detected: false,
        is_test: false,
        debug_adapter: None,
        allow_parallel: false,
        extras: Default::default(),
    };
    ide_run::save_user_configs(&h.root, &[config]).unwrap();
    assert!(
        h.error("execute_run_configuration", json!({"configurationName":"MCP test"}))
            .await
            .contains("no project window")
    );
    h.host.mcp_requests.set_ready("main", true);
    let denied = h.error("execute_run_configuration", json!({"configurationName":"MCP test"}));
    let deny = async {
        let id = h.request().await;
        h.host.mcp_requests.answer("main", id, false, None, false).unwrap();
    };
    let (error, ()) = tokio::join!(denied, deny);
    assert!(error.contains("denied by the user"));
    assert!(h.host.processes.list().is_empty());
    h.events.lock().unwrap().clear();
    let run = h.json("execute_run_configuration", json!({"configurationName":"MCP test","timeout":10000}));
    let allow = async {
        let id = h.request().await;
        h.host.mcp_requests.answer("main", id, true, None, false).unwrap();
    };
    let (result, ()) = tokio::join!(run, allow);
    assert_eq!(result["exitCode"], 7);
    assert!(result["output"].as_str().unwrap().contains("captured-output"));
}

#[tokio::test(flavor = "multi_thread")]
async fn call_hierarchy_is_external_read_only_and_validates_direction() {
    let h = Harness::new();
    h.trust().await;
    let tools = Registry::new(h.host.clone()).tools(&h.root).unwrap();
    let tool = tools.iter().find(|t| t.name == "call_hierarchy").expect("call_hierarchy not listed");
    assert!(tool.read_only);
    assert!(!tool.builtin_only);
    let missing = h.error("call_hierarchy", json!({"filePath":"src/a.txt", "line":1, "column":1})).await;
    assert!(missing.contains("direction"), "{missing}");
    let invalid = h.error("call_hierarchy", json!({"filePath":"src/a.txt", "line":1, "column":1, "direction":"sideways"})).await;
    assert!(invalid.contains("incoming") && invalid.contains("outgoing"), "{invalid}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires rust-analyzer, like language_smoke::rust"]
async fn rust_references_and_rename_through_mcp() {
    let h = Harness::new();
    h.trust().await;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/rust-app");
    for name in ["Cargo.toml", "Cargo.lock"] {
        std::fs::copy(fixture.join(name), h.root.join(name)).unwrap();
    }
    for name in ["lib.rs", "main.rs", "parser.rs"] {
        std::fs::copy(fixture.join("src").join(name), h.root.join("src").join(name)).unwrap();
    }
    let project = h.host.project("main").unwrap();
    let doc = project.documents.open(&h.root.join("src/lib.rs")).unwrap();
    let text = project.documents.text_snapshot(doc.id).unwrap().text;
    let (line, row) = text.lines().enumerate().find(|(_, row)| row.contains("fn format_price")).unwrap();
    let column = row[..row.find("format_price").unwrap()].encode_utf16().count() + 1;
    let args = json!({"filePath":"src/lib.rs", "line":line + 1, "column":column});
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let result = tokio::task::spawn_blocking({
            let host = h.host.clone();
            let root = h.root.clone();
            let args = args.to_string();
            move || Registry::new(host).call(&root, "find_references", &args, CancellationToken::new())
        })
        .await
        .unwrap();
        if let Ok(result) = result {
            let refs: Value = serde_json::from_str(&result).unwrap();
            if refs["locations"].as_array().is_some_and(|locations| {
                locations.iter().any(|l| l["path"].as_str().is_some_and(|p| p.ends_with("main.rs")))
            }) {
                break;
            }
        }
        assert!(std::time::Instant::now() < deadline, "language server did not find format_price references");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let result = h.json("rename_refactoring", json!({"pathInProject":"src/lib.rs", "symbolName":"format_price", "newName":"format_amount", "line":line + 1, "column":column})).await;
    assert_eq!(result["applied"], true, "{result}");
    assert!(project.documents.text_snapshot(doc.id).unwrap().text.contains("format_amount"));
    assert!(std::fs::read_to_string(h.root.join("src/main.rs")).unwrap().contains("format_amount"));
}

// ─── debug tools ─────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn debug_tools_are_listed_with_correct_read_only_flags() {
    let h = Harness::new();
    h.trust().await; // untrusted projects only list read-only tools
    let tools = Registry::new(h.host.clone()).tools(&h.root).unwrap();
    let write_tools = ["start_debug_session", "set_breakpoint", "remove_breakpoint", "debug_control", "stop_debug_session"];
    let read_tools = ["get_debug_state", "evaluate_expression", "wait_for_stop"];
    for name in write_tools.iter().chain(read_tools.iter()) {
        let tool = tools.iter().find(|t| t.name == *name).unwrap_or_else(|| panic!("{name} not listed"));
        assert_eq!(tool.read_only, read_tools.contains(name), "{name} read_only flag");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_and_remove_breakpoints_without_a_session() {
    let h = Harness::new();
    h.trust().await;
    h.host.mcp_requests.set_ready("main", true);

    // Confirmation is required: deny first.
    let error = h.denied("set_breakpoint", json!({"filePath":"src/a.txt", "line":2})).await;
    assert!(error.contains("denied by the user"), "{error}");
    assert!(h.host.debugger.stored_breakpoints(&h.root.join("src/a.txt")).is_empty());

    // Allow: the breakpoint is stored (unverified — no adapter session yet).
    let set = h.confirmed("set_breakpoint", json!({"filePath":"src/a.txt", "line":2})).await;
    assert_eq!(set["breakpoints"][0]["line"], 2, "{set}");
    assert_eq!(set["breakpoints"][0]["verified"], false);
    assert_eq!(h.host.debugger.stored_breakpoints(&h.root.join("src/a.txt")).len(), 1);

    // Setting the same line again updates it (condition), not duplicates.
    let set = h.confirmed("set_breakpoint", json!({"filePath":"src/a.txt", "line":2, "condition":"x > 1"})).await;
    assert_eq!(set["breakpoints"].as_array().unwrap().len(), 1);
    let stored = h.host.debugger.stored_breakpoints(&h.root.join("src/a.txt"));
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].condition.as_deref(), Some("x > 1"));

    // A second line, then remove one line, then clear the file.
    h.confirmed("set_breakpoint", json!({"filePath":"src/a.txt", "line":1})).await;
    let removed = h.confirmed("remove_breakpoint", json!({"filePath":"src/a.txt", "line":2})).await;
    assert_eq!(removed["breakpoints"].as_array().unwrap().len(), 1);
    assert_eq!(removed["breakpoints"][0]["line"], 1);
    let cleared = h.confirmed("remove_breakpoint", json!({"filePath":"src/a.txt"})).await;
    assert!(cleared["breakpoints"].as_array().unwrap().is_empty(), "{cleared}");
    assert!(h.host.debugger.stored_breakpoints(&h.root.join("src/a.txt")).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn debug_tools_validate_arguments_and_report_missing_sessions() {
    let h = Harness::new();
    h.trust().await;
    h.host.mcp_requests.set_ready("main", true);

    assert!(h.error("start_debug_session", json!({})).await.contains("adapter"));
    assert!(h.error("start_debug_session", json!({"adapter":"codelldb", "request":"replay"}))
        .await
        .contains("launch"));
    assert!(h.error("start_debug_session", json!({"adapter":"codelldb", "extraJson":"not json"}))
        .await
        .contains("extraJson"));
    let outside = h.error("set_breakpoint", json!({"filePath":"../../outside.txt", "line":1})).await;
    assert!(outside.contains("outside"), "{outside}");
    assert!(h.error("set_breakpoint", json!({"filePath":"src/a.txt", "line":0}))
        .await
        .contains("positive"));
    assert!(h.error("debug_control", json!({"action":"teleport"})).await.contains("action"));
    assert!(h.error("debug_control", json!({"action":"continue"}))
        .await
        .contains("no live debug session"));
    assert!(h.error("evaluate_expression", json!({"expression":"x"}))
        .await
        .contains("no live debug session"));
    assert!(h.error("stop_debug_session", json!({"sessionId":99}))
        .await
        .contains("not found"));
    assert!(h.error("wait_for_stop", json!({})).await.contains("no live debug session"));
    assert!(h.error("wait_for_stop", json!({"sessionId":0})).await.contains("positive"));
    assert!(h.error("wait_for_stop", json!({"sessionId":99})).await.contains("not found"));

    // Read-only polling works without a session and points at the next step.
    let state = h.json("get_debug_state", json!({})).await;
    assert!(state["sessions"].as_array().unwrap().is_empty(), "{state}");
    assert!(state["hint"].as_str().unwrap().contains("start_debug_session"));
}

#[tokio::test(flavor = "multi_thread")]
async fn start_debug_session_asks_for_confirmation() {
    let h = Harness::new();
    h.trust().await;
    h.host.mcp_requests.set_ready("main", true);
    let error = h
        .denied("start_debug_session", json!({"adapter":"codelldb", "program":"target/debug/app"}))
        .await;
    assert!(error.contains("denied by the user"), "{error}");
    assert!(h.host.debugger.sessions(Some("main")).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn git_commit_stages_files_and_commits_after_confirmation() {
    let h = Harness::new();
    h.trust().await;
    h.host.mcp_requests.set_ready("main", true);
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").current_dir(&h.root).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git(&["init"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["add", "."]);
    git(&["commit", "-m", "Initial"]);
    std::fs::write(h.root.join("src/a.txt"), "changed\n").unwrap();
    std::fs::write(h.root.join("src/b.txt"), "new file\n").unwrap();

    // Denial leaves the history untouched.
    let error = h
        .denied("git_commit", json!({"files":["src/a.txt","src/b.txt"], "message":"agent change"}))
        .await;
    assert!(error.contains("denied by the user"), "{error}");
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1");

    // Approval stages the listed files and commits them.
    let result = h
        .confirmed("git_commit", json!({"files":["src/a.txt","src/b.txt"], "message":"agent change"}))
        .await;
    assert_eq!(result["branch"], git(&["rev-parse", "--abbrev-ref", "HEAD"]), "{result}");
    assert!(!result["commit"].as_str().unwrap().is_empty());
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "2");
    let status = h.json("git_status", json!({"repositoryPathRelativeToProject":"."})).await;
    assert_eq!(status["repositories"][0]["unstagedCount"], 0, "{status}");
    assert_eq!(status["repositories"][0]["stagedCount"], 0);

    // Without `files`, whatever is already staged is committed.
    std::fs::write(h.root.join("src/c.txt"), "staged only\n").unwrap();
    git(&["add", "src/c.txt"]);
    let result = h.confirmed("git_commit", json!({"message":"staged batch"})).await;
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "3");
    assert!(git(&["show", "--stat", "--format="]).contains("src/c.txt"), "{result}");

    // A missing message is rejected before any confirmation is raised.
    let error = h.error("git_commit", json!({})).await;
    assert!(error.contains("message"), "{error}");
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "3");
}

#[tokio::test(flavor = "multi_thread")]
async fn git_branch_creates_and_switches_with_confirmation() {
    let h = Harness::new();
    h.trust().await;
    h.host.mcp_requests.set_ready("main", true);
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").current_dir(&h.root).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git(&["init"]);
    git(&["add", "."]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-m", "Initial"]);
    let default = git(&["rev-parse", "--abbrev-ref", "HEAD"]);

    // A leading dash is rejected before any confirmation is raised.
    let error = h.error("git_branch", json!({"name":"-evil", "create":true})).await;
    assert!(error.contains("must not start with"), "{error}");

    // Denial leaves the current branch alone.
    let error = h.denied("git_branch", json!({"name":"feature", "create":true})).await;
    assert!(error.contains("denied by the user"), "{error}");
    assert_eq!(git(&["rev-parse", "--abbrev-ref", "HEAD"]), default);

    // Approval creates and switches; switching back needs no `create`.
    let result = h.confirmed("git_branch", json!({"name":"feature", "create":true})).await;
    assert_eq!(result["branch"], "feature", "{result}");
    assert_eq!(git(&["rev-parse", "--abbrev-ref", "HEAD"]), "feature");
    let result = h.confirmed("git_branch", json!({"name":default})).await;
    assert_eq!(result["branch"], default, "{result}");
}
