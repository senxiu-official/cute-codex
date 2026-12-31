use super::*;
use codex_apply_patch::apply_patch;
use codex_apply_patch::parse_patch;
use codex_apply_patch::verify_apply_patch_args;
use codex_exec_server::LOCAL_FS;
use std::fs;
use std::sync::Mutex;

async fn run(body: &str, existing: &[(&str, &str)], replace: Option<&str>) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let cwd = PathUri::from_host_native_path(dir.path()).unwrap();
    let fs = LOCAL_FS.as_ref();
    for (name, content) in existing {
        fs::write(dir.path().join(name), content).unwrap();
    }
    let patch = format!("*** Begin Patch\n{body}\n*** End Patch");
    let action = verify_apply_patch_args(parse_patch(&patch).unwrap(), &cwd, fs, None)
        .await
        .unwrap();
    if let Some(text) = replace {
        fs::write(dir.path().join("a.md"), text).unwrap();
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&events);
    let writer = Arc::new(MemoryWriter::new(
        cwd.clone(),
        false,
        CancellationToken::new(),
        move |method, params| {
            record
                .lock()
                .unwrap()
                .push(json!({"method":method, "params":params}));
            Box::pin(async { Some(json!({"tracked":true, "writeId":"opaque"})) })
        },
    ));
    let pending = writer
        .begin(
            &action,
            ThreadId::new(),
            "turn",
            "call",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let result = apply_patch(&patch, &cwd, &mut Vec::new(), &mut Vec::new(), fs, None).await;
    match result {
        Ok(delta) => finish(pending, &delta, false).await,
        Err(e) => finish(pending, e.delta(), true).await,
    }
    Arc::try_unwrap(events).unwrap().into_inner().unwrap()
}

#[tokio::test]
async fn hashes_execution_not_proposal_and_never_sends_bodies() {
    let events = run(
        "*** Update File: a.md\n@@\n-old\n+new",
        &[("a.md", "old\n")],
        Some("private\r\nold\r\n"),
    )
    .await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["method"], "cutex/memory/write/begin");
    let begin = &events[0]["params"];
    assert_eq!(begin["operation"], "update");
    assert_eq!(events[1]["method"], "cutex/memory/write/finish");
    let end = &events[1]["params"];
    assert_eq!(
        end,
        &json!({
            "threadId":begin["threadId"],"turnId":"turn","callId":"call","path":begin["path"],
            "writeId":"opaque","outcome":"verified",
            "beforeSha256":digest("private\r\nold\r\n"),"afterSha256":digest("private\r\nnew\r\n")
        })
    );
}

#[tokio::test]
async fn absent_empty_overwrite_and_delete_are_distinct() {
    for existing in [None, Some(""), Some("old\n")] {
        let files: Vec<_> = existing.map(|s| ("a.md", s)).into_iter().collect();
        let events = run("*** Add File: a.md\n+new", &files, None).await;
        let end = &events[1]["params"];
        assert_eq!(end["outcome"], "verified");
        assert_eq!(end["beforeSha256"], json!(existing.map(digest)));
        assert_eq!(end["afterSha256"], digest("new\n"));
    }
    let events = run("*** Delete File: a.md", &[("a.md", "")], None).await;
    assert_eq!(events[1]["params"]["beforeSha256"], digest(""));
    assert_eq!(events[1]["params"]["afterSha256"], Value::Null);
}

#[tokio::test]
async fn neither_end_of_move_or_failed_patch_can_be_selected() {
    let events = run(
        "*** Update File: a.md\n*** Move to: b.md\n@@\n-old\n+new",
        &[("a.md", "old\n")],
        None,
    )
    .await;
    assert_eq!(events.len(), 4);
    for event in &events[2..] {
        assert_eq!(event["params"]["outcome"], "unknown");
    }
    let events = run(
        "*** Add File: b.md\n+b\n*** Update File: a.md\n@@\n-old\n+new",
        &[("a.md", "old\n")],
        Some("changed\n"),
    )
    .await;
    assert_eq!(events.len(), 4);
    for event in &events[2..] {
        assert_ne!(event["params"]["outcome"], "verified");
    }
}

#[tokio::test]
async fn ordinary_paths_index_and_nested_files_do_not_call_host() {
    #[cfg(windows)]
    assert!(
        run("*** Add File: memory.md\n+index alias", &[], None)
            .await
            .is_empty()
    );
    let events = run("*** Add File: src/regular.md\n+one\n*** Add File: MEMORY.md\n+two\n*** Add File: _config.md\n+three\n*** Add File: code.rs\n+four", &[], None).await;
    assert!(events.is_empty());
}

fn busy() -> Value {
    json!({"tracked":false,"reason":"memory_rewind_busy","retryAfterMs":250})
}

fn scripted(pause: bool, replies: Vec<Option<Value>>) -> MemoryWriter {
    let replies = Mutex::new(replies.into_iter());
    MemoryWriter::new(
        PathUri::from_host_native_path(std::env::temp_dir()).unwrap(),
        pause,
        CancellationToken::new(),
        move |method, params| {
            assert_eq!(method, "cutex/memory/write/begin");
            assert_eq!(params, json!({"callId":"same"}));
            let reply = replies.lock().unwrap().next().expect("unexpected retry");
            Box::pin(async move { reply })
        },
    )
}

#[tokio::test(start_paused = true)]
async fn explicit_barrier_waits_and_requires_positive_admission() {
    let cancel = CancellationToken::new();
    let params = json!({"callId":"same"});
    let ok = json!({"tracked":true,"writeId":"id"});
    let started = Instant::now();
    let writer = scripted(false, vec![Some(busy()), Some(busy()), Some(ok.clone())]);
    assert_eq!(
        writer.admit(&params, &cancel).await.unwrap().as_deref(),
        Some("id")
    );
    assert_eq!(started.elapsed(), 2 * RETRY);
    for retry in [
        None,
        Some(json!({"tracked":false,"reason":"unavailable"})),
        Some(json!({"tracked":true})),
    ] {
        let writer = scripted(true, vec![Some(busy()), retry]);
        assert!(writer.admit(&params, &cancel).await.is_err());
    }
    let queue = json!({"tracked":false,"reason":"busy"});
    for first in [None, Some(queue)] {
        assert_eq!(
            scripted(false, vec![first.clone()])
                .admit(&params, &cancel)
                .await
                .unwrap(),
            None
        );
        let writer = scripted(true, vec![first, Some(ok.clone())]);
        assert_eq!(
            writer.admit(&params, &cancel).await.unwrap().as_deref(),
            Some("id")
        );
    }
    let skip = scripted(
        true,
        vec![Some(json!({"tracked":false,"reason":"unsupported"}))],
    );
    assert_eq!(skip.admit(&params, &cancel).await.unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn barrier_deadline_cancel_and_disconnect_stop_retries() {
    let params = json!({"callId":"same"});
    let writer = scripted(true, vec![Some(busy()); 521]);
    let started = Instant::now();
    assert!(
        writer
            .admit(&params, &CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(started.elapsed(), MAX_WAIT);
    for disconnect in [false, true] {
        let writer = scripted(false, vec![Some(busy())]);
        let cancel = CancellationToken::new();
        let admission = writer.admit(&params, &cancel);
        tokio::pin!(admission);
        assert!(futures::poll!(&mut admission).is_pending());
        if disconnect {
            writer.disconnect.cancel()
        } else {
            cancel.cancel()
        }
        assert!(admission.await.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn denied_topic_closes_already_admitted_sibling_before_patch_execution() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = PathUri::from_host_native_path(dir.path()).unwrap();
    let patch = "*** Begin Patch\n*** Add File: a.md\n+a\n*** Add File: b.md\n+b\n*** End Patch";
    let action =
        verify_apply_patch_args(parse_patch(patch).unwrap(), &cwd, LOCAL_FS.as_ref(), None)
            .await
            .unwrap();
    let finished = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&finished);
    let replies = Mutex::new(vec![Some(busy()), None].into_iter());
    let writer = Arc::new(MemoryWriter::new(
        cwd,
        true,
        CancellationToken::new(),
        move |method, params| {
            let reply = if method.ends_with("/finish") {
                recorded.lock().unwrap().push(params);
                None
            } else if params["path"].as_str().unwrap().ends_with("a.md") {
                Some(json!({"tracked":true,"writeId":"sibling"}))
            } else {
                replies.lock().unwrap().next().unwrap()
            };
            Box::pin(async move { reply })
        },
    ));
    assert!(
        writer
            .begin(
                &action,
                ThreadId::new(),
                "turn",
                "call",
                &CancellationToken::new()
            )
            .await
            .is_err()
    );
    let finished = finished.lock().unwrap();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["writeId"], "sibling");
    assert_eq!(finished[0]["outcome"], "failed");
}
