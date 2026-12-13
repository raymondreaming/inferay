use inferay_core::agent_protocol::{
    AgentProtocolContext, CodexProtocolState, ProtocolEmission, ProtocolFiles,
};
use serde_json::json;
use std::path::PathBuf;

#[test]
fn protocol_diffs_use_supplied_snapshots_without_reading_files() {
    let mut state = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/repo");
    let path = PathBuf::from("/repo/file.rs");
    let params = json!({"item":{"type":"fileChange","changes":[{"path":"file.rs"}]}});
    let mut files = ProtocolFiles {
        roots: vec![PathBuf::from("/repo")],
        snapshots: [(path.clone(), Some("before".into()))].into(),
    };
    assert_eq!(
        state.snapshot_paths_for_notification(&context, "item/started", &params, &files.roots),
        std::slice::from_ref(&path)
    );
    state.handle_notification(&mut context, "item/started", &params, &files);
    context.take_emissions();
    files.snapshots.insert(path.clone(), Some("after".into()));
    // Some providers omit paths on completion; use the paths recorded at start.
    let complete = json!({"item":{"type":"fileChange"}});
    assert_eq!(
        state.snapshot_paths_for_notification(&context, "item/completed", &complete, &files.roots),
        std::slice::from_ref(&path)
    );
    state.handle_notification(&mut context, "item/completed", &complete, &files);
    let emissions = context.take_emissions();
    assert!(emissions.iter().any(|event| matches!(event, ProtocolEmission::Chat(value)
        if value["content_block"]["name"] == "Edit"
        && value["content_block"]["input"] == json!({"file_path":"file.rs","old_string":"before","new_string":"after"}))));
    assert!(emissions.contains(&ProtocolEmission::FileChange(vec![path])));
}

#[test]
fn protocol_snapshot_requests_stay_inside_supplied_roots() {
    let state = CodexProtocolState::default();
    let context = AgentProtocolContext::new("/repo");
    let roots = vec![PathBuf::from("/repo"), PathBuf::from("/reference")];
    let params = json!({"item":{"type":"fileChange","changes":[
        {"path":"../outside"}, {"path":"file.rs"}, {"path":"file.rs"}, {"path":"/reference/file.rs"}
    ]}});
    assert_eq!(
        state.snapshot_paths_for_notification(&context, "item/started", &params, &roots),
        [
            PathBuf::from("/repo/file.rs"),
            PathBuf::from("/reference/file.rs")
        ]
    );
    assert!(
        state
            .snapshot_paths_for_notification(
                &context,
                "item/agentMessage/delta",
                &json!({"delta":"text"}),
                &roots
            )
            .is_empty()
    );
}

#[test]
fn claude_retains_tool_results_without_echoing_user_prompts() {
    let mut state = inferay_core::agent_protocol::ClaudeProtocolState::default();
    let mut context = AgentProtocolContext::new("/run");
    state.handle_event(
        &mut context,
        json!({"type":"user","message":{"content":[{"type":"text","text":"Original prompt"}]}}),
    );
    assert!(context.take_emissions().is_empty());
    let result = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"probe","is_error":true,"content":"operation not permitted"}]}});
    state.handle_event(&mut context, result.clone());
    assert_eq!(
        context.take_emissions(),
        vec![ProtocolEmission::Chat(result)]
    );
}

#[test]
fn codex_code_mode_results_survive_without_command_items() {
    let mut state = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/run");
    state.handle_notification(&mut context, "rawResponseItem/completed", &json!({"item":{"type":"custom_tool_call_output","call_id":"probe","output":"operation not permitted"}}), &ProtocolFiles::default());
    let emissions = context.take_emissions();
    assert!(
        emissions
            .iter()
            .any(|event| matches!(event, ProtocolEmission::Chat(value)
        if value.pointer("/message/content/0/content") == Some(&json!("operation not permitted"))))
    );
}

#[test]
fn codex_usage_notifications_preserve_cumulative_snapshots() {
    let mut state = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/fixture");
    for input in [10, 30] {
        let usage = serde_json::json!({"total":{"inputTokens":input,"outputTokens":4,"cachedInputTokens":2,"reasoningOutputTokens":1,"totalTokens":input+4},"last":{"inputTokens":10,"outputTokens":2}});
        state.handle_notification(
            &mut context,
            "thread/tokenUsage/updated",
            &serde_json::json!({"threadId":"thread","turnId":"turn","tokenUsage":usage}),
            &ProtocolFiles::default(),
        );
        let emissions = context.take_emissions();
        assert_eq!(emissions.len(), 1);
        let ProtocolEmission::Chat(event) = &emissions[0] else {
            panic!("Missing usage emission");
        };
        assert_eq!(event["type"], "inferay.usage");
        assert_eq!(event["usage"], usage);
    }
}

#[test]
fn codex_thread_names_follow_the_active_session() {
    use inferay_core::agent_protocol::{
        AgentProtocolContext, CodexProtocolState, ProtocolEmission, ProtocolFiles,
    };
    let mut state = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/repo");
    context.session_id = Some("current".into());
    for (id, title) in [
        ("other", "Wrong title"),
        ("current", "  "),
        ("current", "Fix repository picker"),
    ] {
        state.handle_notification(
            &mut context,
            "thread/name/updated",
            &serde_json::json!({"threadId":id,"threadName":title}),
            &ProtocolFiles::default(),
        );
    }
    assert_eq!(
        context.emissions,
        vec![ProtocolEmission::Title("Fix repository picker".into())]
    );
}

#[test]
fn codex_connector_calls_are_visible_before_completion_and_keep_their_results() {
    use inferay_core::chat_protocol::ChatMessageBuffer;
    let mut state = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/repo");
    let mut transcript = ChatMessageBuffer::default();
    let a = json!({"id":"a","type":"mcpToolCall","server":"github","tool":"list_issues","arguments":{"repo":"example"}});
    let b = json!({"id":"b","type":"dynamicToolCall","tool":"inspect_project","arguments":{}});
    for item in [&a, &b] {
        state.handle_notification(
            &mut context,
            "item/started",
            &json!({"item":item}),
            &ProtocolFiles::default(),
        );
        for emission in context.take_emissions() {
            if let ProtocolEmission::Chat(event) = emission {
                transcript.apply_event(&event);
            }
        }
    }
    assert_eq!(transcript.messages().len(), 2);
    assert!(
        transcript
            .messages()
            .iter()
            .all(|m| m.is_streaming == Some(true))
    );
    assert_eq!(
        transcript.messages()[0]
            .render
            .as_ref()
            .unwrap()
            .display
            .as_ref()
            .unwrap()
            .source
            .as_ref()
            .unwrap()
            .server_id,
        "github"
    );
    let mut completed = a;
    completed["result"] = json!({"content":[{"type":"text","text":"Found three issues"}],"structuredContent":{"count":3}});
    state.handle_notification(
        &mut context,
        "item/completed",
        &json!({"item":completed}),
        &ProtocolFiles::default(),
    );
    for emission in context.take_emissions() {
        if let ProtocolEmission::Chat(event) = emission {
            transcript.apply_event(&event);
        }
    }
    assert_eq!(transcript.messages().len(), 2);
    assert_eq!(transcript.messages()[0].is_streaming, Some(false));
    assert!(
        transcript.messages()[0]
            .content
            .contains("Found three issues")
    );
    assert!(transcript.messages()[0].content.contains("\"count\": 3"));
    assert_eq!(transcript.messages()[1].is_streaming, Some(true));
    assert!(
        transcript.messages()[0]
            .render
            .as_ref()
            .unwrap()
            .continues_after
    );
}

#[test]
fn codex_progress_summaries_and_plans_update_visible_transcript_rows() {
    let mut protocol = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/repo");
    let mut buffer = inferay_core::chat_protocol::ChatMessageBuffer::default();
    for (method, params) in [
        (
            "item/reasoning/summaryTextDelta",
            json!({"turnId":"t","itemId":"r","summaryIndex":0,"delta":"Checking "}),
        ),
        (
            "item/reasoning/summaryTextDelta",
            json!({"turnId":"t","itemId":"r","summaryIndex":0,"delta":"repository changes."}),
        ),
        (
            "turn/plan/updated",
            json!({"turnId":"t","plan":[{"step":"Inspect changes","status":"inProgress"}]}),
        ),
        (
            "turn/plan/updated",
            json!({"turnId":"t","plan":[{"step":"Inspect changes","status":"completed"}]}),
        ),
    ] {
        protocol.handle_notification(&mut context, method, &params, &ProtocolFiles::default());
        for emission in context.take_emissions() {
            if let ProtocolEmission::Chat(event) = emission {
                buffer.apply_event(&event);
            }
        }
    }
    let messages = buffer.messages();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "system");
    assert_eq!(messages[0].content, "Checking repository changes.");
    assert!(messages[1].content.contains("✓ Inspect changes"));
    assert!(!messages[1].content.contains('●'));
}

#[test]
fn tool_results_reach_transcript_and_preserve_the_matching_input() {
    let mut buffer = inferay_core::chat_protocol::ChatMessageBuffer::default();
    for id in ["a", "b"] {
        buffer.apply_event(&json!({"type":"content_block_start","content_block":{"type":"tool_use","id":id,"name":"Read","input":{"file_path":id}}}));
        buffer.apply_event(&json!({"type":"content_block_stop"}));
    }
    buffer.apply_event(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"contents of a"}]}}));
    let messages = buffer.messages();
    assert_eq!(messages.len(), 2);
    assert!(messages[0].content.contains("file_path"));
    assert!(messages[0].content.contains("contents of a"));
    assert!(!messages[1].content.contains("contents of a"));
}

#[test]
fn codex_raw_tool_calls_and_outputs_share_one_visible_row() {
    let mut state = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/repo");
    let mut buffer = inferay_core::chat_protocol::ChatMessageBuffer::default();
    for item in [
        json!({"type":"function_call","call_id":"code-1","name":"exec","arguments":"pwd"}),
        json!({"type":"function_call_output","call_id":"code-1","output":"/repo"}),
    ] {
        state.handle_notification(
            &mut context,
            "rawResponseItem/completed",
            &json!({"item":item}),
            &ProtocolFiles::default(),
        );
        for event in context.take_emissions() {
            if let ProtocolEmission::Chat(event) = event {
                buffer.apply_event(&event);
            }
        }
    }
    assert_eq!(buffer.messages().len(), 1);
    assert_eq!(buffer.messages()[0].tool_name.as_deref(), Some("exec"));
    assert!(buffer.messages()[0].content.contains("pwd"));
    assert!(buffer.messages()[0].content.contains("/repo"));
}

#[test]
fn provider_hooks_are_visible_until_completion() {
    let mut state = CodexProtocolState::default();
    let mut context = AgentProtocolContext::new("/repo");
    let mut buffer = inferay_core::chat_protocol::ChatMessageBuffer::default();
    for method in ["hook/started", "hook/completed"] {
        state.handle_notification(&mut context, method, &json!({"turnId":"turn","run":{"id":"hook","eventName":"sessionStart","sourcePath":"/hooks.json","status":if method.ends_with("started") {"running"} else {"completed"},"entries":[]}}), &ProtocolFiles::default());
        for event in context.take_emissions() {
            if let ProtocolEmission::Chat(event) = event {
                buffer.apply_event(&event);
            }
        }
        assert_eq!(buffer.messages().len(), 1);
        assert_eq!(
            buffer.messages()[0].is_streaming,
            Some(method.ends_with("started"))
        );
    }
    assert!(buffer.messages()[0].content.contains("completed"));
}

#[test]
fn afk_updates_become_reply_progress_and_one_tool_row_with_its_changed_file_once() {
    let mut state = inferay_core::agent_protocol::AfkProtocolState::default();
    let mut context = AgentProtocolContext::new("/repo");
    context.session_id = Some("s1".into());
    for update in [
        json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Planning"}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Editing "}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"now."}}),
        json!({"sessionUpdate":"tool_call","toolCallId":"t1","title":"write_file a.rs","status":"pending",
            "content":[{"type":"diff","path":"/repo/a.rs","oldText":"","newText":"x"}]}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed",
            "content":[{"type":"diff","path":"/repo/a.rs","oldText":"","newText":"x"},
                {"type":"content","content":{"type":"text","text":"wrote a.rs"}}]}),
    ] {
        state.handle_update(&mut context, &update);
    }
    state.finalize_open_block(&mut context);
    let emissions = context.take_emissions();
    let chats: Vec<_> = emissions
        .iter()
        .filter_map(|emission| match emission {
            ProtocolEmission::Chat(value) => Some(value),
            _ => None,
        })
        .collect();
    assert!(chats.iter().any(|chat| chat["type"] == "inferay.progress"
        && chat["id"] == "afk-thought:s1:1"
        && chat["delta"] == "Planning"));
    let tools: Vec<_> = chats
        .iter()
        .filter(|chat| chat["type"] == "inferay.tool")
        .collect();
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .all(|tool| tool["id"] == "afk-tool:t1" && tool["name"] == "write_file a.rs")
    );
    assert_eq!(
        (tools[0]["done"].clone(), tools[1]["done"].clone()),
        (json!(false), json!(true))
    );
    assert_eq!(tools[1]["output"], "wrote a.rs");
    let changes: Vec<_> = emissions
        .iter()
        .filter_map(|emission| match emission {
            ProtocolEmission::FileChange(paths) => Some(paths.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(changes, [vec![PathBuf::from("/repo/a.rs")]]);
    assert_eq!(state.last_assistant_message(), "Editing now.");
}

#[test]
fn providers_share_reply_fragments_and_preserve_extra_fields() {
    let mut context = AgentProtocolContext::new("/run");
    let mut codex = CodexProtocolState::default();
    for _ in 0..2 {
        codex.handle_notification(
            &mut context,
            "item/agentMessage/delta",
            &json!({"delta":"hello"}),
            &ProtocolFiles::default(),
        );
    }
    assert_eq!(
        context
            .emissions
            .iter()
            .filter(
                |e| matches!(e, ProtocolEmission::Status { status, .. } if status == "responding")
            )
            .count(),
        1
    );
    let mut claude = inferay_core::agent_protocol::ClaudeProtocolState::default();
    let mut event = json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}});
    claude.handle_event(&mut context, json!({"type":"stream_event","event":event}));
    event["is_error"] = json!(true);
    claude.handle_event(&mut context, event.clone());
    assert!(context.emissions.ends_with(&[
        ProtocolEmission::TextDelta {
            index: None,
            text: "hello".into()
        },
        ProtocolEmission::TextDelta {
            index: Some(0),
            text: "hello".into()
        },
        ProtocolEmission::Chat(event),
    ]));
}
