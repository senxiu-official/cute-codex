//! Exercise the ordinary tool turn in a private home while its local rules are invalid.
use anyhow::Result;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use serde_json::json;

#[tokio::test]
async fn unavailable_exec_rules_keep_chat_and_reject_execution() -> Result<()> {
    let mut builder = test_codex().with_config(|config| {
        let rules = config.codex_home.join("rules");
        std::fs::create_dir_all(&rules).expect("private rules directory");
        std::fs::write(
            rules.join("valid.rules"),
            r#"prefix_rule(pattern=["echo"], decision="forbidden")"#,
        )
        .expect("valid rule");
        std::fs::write(rules.join("broken.rules"), "# fixture\nprefix_rule(")
            .expect("invalid rule");
    });
    let server = start_mock_server().await;
    let test = builder.build_with_auto_env(&server).await?;
    let args = serde_json::to_string(&json!({"cmd":"echo harmless-fixture"}))?;
    mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("r1"),
            ev_function_call("fixture", "exec_command", &args),
            ev_completed("r1"),
        ]),
    )
    .await;
    let result = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("m1", "chat still works"),
            ev_completed("r2"),
        ]),
    )
    .await;
    test.submit_turn("check the fixture").await?;
    let request = result.single_request();
    let output = request
        .function_call_output_text("fixture")
        .expect("tool denial returned to the model");
    assert!(
        output.contains("Rejected")
            && output.contains("broken.rules:2")
            && output.contains("用户规则文件解析失败")
            && output.contains("修好规则文件后重启该智能体的运行时"),
        "{output}"
    );
    Ok(())
}
