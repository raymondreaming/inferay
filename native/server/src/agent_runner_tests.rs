use super::*;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn provider_stderr_preserves_partial_diagnostics_and_read_error() {
    struct FailedStream;
    impl AsyncRead for FailedStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("read failure")))
        }
    }
    let stream = b"diagnostic \xe2\x82".as_slice().chain(FailedStream);
    let (text, error) = drain_bounded(stream).await;
    assert_eq!(text, "diagnostic �");
    assert_eq!(error.unwrap().to_string(), "read failure");
}

#[tokio::test]
async fn provider_stderr_retains_a_unicode_tail_across_read_boundaries() {
    let (mut writer, reader) = tokio::io::duplex(8192);
    let writing = tokio::spawn(async move {
        let mut bytes = vec![b'x'; 300_000];
        bytes.extend_from_slice("😀".repeat(32_000).as_bytes());
        bytes.extend_from_slice(&[0xe2, 0x82]); // Incomplete UTF-8 at EOF.
        for chunk in bytes.chunks(4093) {
            writer.write_all(chunk).await.unwrap();
        }
    });
    let (text, error) = drain_bounded(reader).await;
    assert!(error.is_none());
    writing.await.unwrap();
    // The final 64,000 UTF-16 units start inside an emoji and end at the
    // replacement character for the incomplete byte sequence.
    assert_eq!(text, format!("�{}�", "😀".repeat(31_999)));
}

#[tokio::test]
async fn provider_progresses_during_slow_emission_and_drains_before_returning() {
    let (applying, applied) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let mut applying = Some(applying);
    let mut released = Some(released);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        drive_protocol(
            |sender| async move {
                sender
                    .send(ProtocolEmission::System("first".into()))
                    .await
                    .unwrap();
                // Simulate a provider that needs polling while the first durable
                // write is pending. The old select/await loop deadlocks here.
                applied.await.unwrap();
                sender
                    .send(ProtocolEmission::System("second".into()))
                    .await
                    .unwrap();
                release.send(()).unwrap();
                "complete"
            },
            |emission| {
                let applying = applying.take();
                let released = released.take();
                let seen = seen.clone();
                async move {
                    if let Some(applying) = applying {
                        applying.send(()).unwrap();
                        released.unwrap().await.unwrap();
                    }
                    let ProtocolEmission::System(text) = emission else {
                        panic!("unexpected emission")
                    };
                    seen.lock().unwrap().push(text);
                }
            },
        ),
    )
    .await
    .expect("provider must keep progressing during a pending write");
    assert_eq!(output, "complete");
    assert_eq!(*seen.lock().unwrap(), ["first", "second"]);
}

#[tokio::test]
async fn slow_consumer_bounds_queued_events_and_preserves_delivery_order() {
    let (applying, applied) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let mut first = Some((applying, released));
    let seen = Arc::new(Mutex::new(Vec::new()));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        drive_protocol(
            |sender| async move {
                sender
                    .send(ProtocolEmission::System("0".into()))
                    .await
                    .unwrap();
                applied.await.unwrap();
                for index in 1..=PROTOCOL_BUFFER_CAPACITY {
                    sender
                        .send(ProtocolEmission::System(index.to_string()))
                        .await
                        .unwrap();
                }
                assert_eq!(sender.sender.capacity(), 0);
                release.send(()).unwrap();
                sender
                    .send(ProtocolEmission::System(
                        (PROTOCOL_BUFFER_CAPACITY + 1).to_string(),
                    ))
                    .await
                    .unwrap();
            },
            |emission| {
                let first = first.take();
                let seen = seen.clone();
                async move {
                    if let Some((applying, released)) = first {
                        applying.send(()).unwrap();
                        released.await.unwrap();
                    }
                    let ProtocolEmission::System(text) = emission else {
                        panic!("unexpected emission")
                    };
                    seen.lock().unwrap().push(text.parse::<usize>().unwrap());
                }
            },
        ),
    )
    .await
    .expect("backpressure must resume when the consumer drains");
    assert_eq!(
        *seen.lock().unwrap(),
        (0..=PROTOCOL_BUFFER_CAPACITY + 1).collect::<Vec<_>>()
    );
}

struct Fixture {
    root: PathBuf,
    binary: PathBuf,
}
impl Fixture {
    fn new(mode: &str) -> Self {
        let root = std::env::temp_dir().join(format!("inferay-codex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("codex");
        let script = r##"#!/usr/bin/python3
import json,sys,time
MODE = '__MODE__'
goal_checks = 0
def send(value):
 print(json.dumps(value), flush=True)
for line in sys.stdin:
 m=json.loads(line)
 method=m.get('method')
 with open('requests.jsonl','a') as log: log.write(json.dumps(m)+'\n')
 if method=='initialize': send({'id':m['id'],'result':{}})
 elif method=='config/read':
  if MODE=='noisy':
   while True:
    send({'method':'thread/status/changed','params':{}})
    time.sleep(0.05)
  # Server and client IDs may collide. Wait for the server-request reply.
  send({'id':m['id'],'method':'future/request','params':{}})
  answer=json.loads(sys.stdin.readline())
  assert answer['error']['code']==-32601
  provider = 'inferay_openai_http' if 'model_provider="inferay_openai_http"' in sys.argv else 'openai'
  if MODE=='resume-custom': provider='custom'
  send({'id':m['id'],'result':{'config':{'model_provider':provider}}})
 elif method=='thread/read':
  send({'id':m['id'],'result':{'thread':{'id':m['params']['threadId'],'modelProvider':'openai' if MODE=='resume-openai' else 'inferay_openai_http'}}})
 elif method=='thread/resume':
  assert ('model_provider="inferay_openai_http"' in sys.argv) == (MODE not in ['resume-openai','resume-custom'])
  if MODE in ['resume-large','resume-openai','resume-custom']:
   turns=[] if m['params'].get('excludeTurns') else [{'image':'x'*(33*1024*1024)}]
   send({'id':m['id'],'result':{'thread':{'id':'saved-thread','turns':turns}}})
  elif MODE=='resume-oversize': send({'id':m['id'],'result':{'payload':'x'*(33*1024*1024)}})
  else: send({'id':m['id'],'error':{'code':-32000,'message':'resume unavailable'}})
 elif method=='thread/start':
  if MODE=='slow-start': time.sleep(16)
  tools=m['params']['dynamicTools']
  assert all(tool.get('type')=='function' for tool in tools), 'mixed canonical and legacy dynamic tools'
  assert any(tool['name']=='inferay_projects' for tool in tools)
  assert 'model_provider="inferay_openai_http"' in sys.argv
  assert any('supports_websockets=false' in arg for arg in sys.argv)
  send({'id':m['id'],'result':{'thread':{'id':'fixture-thread'}}})
 elif method=='thread/goal/get':
  goal_checks += 1
  if MODE.startswith('goal-') and goal_checks == 1:
   def next_turn():
    send({'method':'turn/started','params':{'threadId':'child','turn':{'id':'child-turn','rootTurnId':'child-turn'}}})
    send({'method':'turn/started','params':{'threadId':'fixture-thread','turn':{'id':'nested','rootTurnId':'other-root'}}})
    send({'method':'turn/started','params':{'threadId':'fixture-thread','turn':{'id':'fixture-turn','rootTurnId':'fixture-turn'}}})
    send({'method':'turn/started','params':{'threadId':'fixture-thread','turn':{'id':'goal-turn','rootTurnId':'fixture-turn'}}})
    send({'method':'item/completed','params':{'threadId':'fixture-thread','turnId':'goal-turn','item':{'type':'agentMessage','text':'goal finished'}}})
    if MODE != 'goal-control':
     send({'method':'turn/completed','params':{'threadId':'fixture-thread','turn':{'id':'fixture-turn','status':'completed'}}})
     send({'method':'turn/completed','params':{'threadId':'fixture-thread','turn':{'id':'goal-turn','status':'completed'}}})
    open('continued','w').write('ready')
   if MODE=='goal-early': next_turn()
   send({'id':m['id'],'result':{'goal':{'status':'active'}}})
   if MODE in ['goal-late','goal-control']:
    time.sleep(0.05)
    next_turn()
   elif MODE not in ['goal-early']:
    status=MODE.removeprefix('goal-')
    send({'method':'thread/goal/updated','params':{'threadId':'fixture-thread','goal':{'status':status}}})
  else: send({'id':m['id'],'result':{'goal':None}})
 elif method=='turn/steer':
  assert m['params']['expectedTurnId']=='goal-turn'
  send({'id':m['id'],'result':{}})
 elif method=='mcpServerStatus/list': send({'id':m['id'],'result':{'data':[],'nextCursor':None}})
 elif method=='turn/start':
  if MODE=='early':
   send({'method':'item/completed','params':{'threadId':'child','turnId':'child-turn','item':{'type':'agentMessage','text':'child output'}}})
   send({'method':'turn/completed','params':{'threadId':'child','turn':{'id':'child-turn','status':'completed'}}})
   send({'method':'item/completed','params':{'threadId':'fixture-thread','turnId':'fixture-turn','item':{'type':'agentMessage','text':'root output'}}})
   send({'method':'turn/completed','params':{'threadId':'fixture-thread','turn':{'id':'fixture-turn','status':'completed'}}})
  send({'id':m['id'],'result':{'turn':{'id':'fixture-turn'}}})
  if MODE=='children' or MODE.startswith('goal-'):
   send({'method':'item/completed','params':{'threadId':'child','turnId':'child-turn','item':{'type':'agentMessage','text':'child output'}}})
   send({'method':'turn/completed','params':{'threadId':'child','turn':{'id':'child-turn','status':'completed'}}})
   send({'method':'turn/completed','params':{'threadId':'fixture-thread','turn':{'id':'old-turn','status':'completed'}}})
   send({'method':'item/completed','params':{'threadId':'fixture-thread','turnId':'fixture-turn','item':{'type':'agentMessage','text':'root output'}}})
   send({'method':'turn/completed','params':{'threadId':'fixture-thread','turn':{'id':'fixture-turn','status':'completed'}}})
  if MODE in ['resume-large','resume-openai','resume-custom']:
   send({'method':'item/completed','params':{'threadId':'saved-thread','turnId':'fixture-turn','item':{'type':'agentMessage','text':'resumed without history'}}})
   send({'method':'turn/completed','params':{'threadId':'saved-thread','turn':{'id':'fixture-turn','status':'completed'}}})
  if MODE=='questions':
   send({'id':'questions','method':'item/tool/requestUserInput','params':{'questions':[{'id':'color','question':'Color?'},{'id':'size','question':'Size?'}]}})
   send({'id':'approval','method':'item/commandExecution/requestApproval','params':{'availableDecisions':['accept','decline']}})
  if MODE in ['unsupported','slow-start']: send({'id':'server-question','method':'future/request','params':{}})
 elif m.get('id')=='questions':
  assert m['result']['answers']=={'color':{'answers':['blue']},'size':{'answers':['large']}}
 elif m.get('id')=='approval':
  assert m['result']['decision']=='decline'
  send({'method':'item/completed','params':{'item':{'type':'agentMessage','text':'answered separately'}}})
  send({'method':'turn/completed','params':{'turn':{'id':'fixture-turn','status':'completed'}}})
 elif method=='turn/interrupt':
  if MODE=='goal-control':
   assert m['params']['turnId']=='goal-turn'
   send({'id':m['id'],'result':{}})
   send({'method':'turn/completed','params':{'threadId':'fixture-thread','turn':{'id':'goal-turn','status':'interrupted'}}})
  # Other modes simulate an unresponsive model request.
 elif m.get('id')=='server-question':
  assert m['error']['code']==-32601
  send({'method':'item/completed','params':{'item':{'type':'agentMessage','text':'recovered'}}})
  send({'method':'turn/completed','params':{'turn':{'id':'fixture-turn','status':'completed'}}})
"##.replace("__MODE__", mode);
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, binary }
    }
    fn invocation(&self, resume: bool) -> CodexInvocationContext {
        CodexInvocationContext {
            cwd: self.root.clone(),
            reference_paths: vec![],
            images: vec![],
            model: None,
            reasoning_level: None,
            developer_instructions: None,
            session_id: resume.then(|| "saved-thread".into()),
            mcp_servers: None,
        }
    }
    fn handle(&self) -> AgentProcessHandle {
        let skills = Arc::new(tokio::sync::Mutex::new(
            PromptStore::open(self.root.join("bundled.json"), self.root.join("local.json"))
                .unwrap(),
        ));
        let projects = crate::project_runtime::ProjectRuntime::open(
            &self.root,
            skills.clone(),
            RuntimePidTracker::new(self.root.join("pids.json")),
        )
        .unwrap();
        AgentProcessHandle::with_skills(skills).with_projects(projects)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn inventory_discards_unsolicited_chat_events_without_filling_a_queue() {
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("provider");
    std::fs::write(&binary, r#"#!/usr/bin/python3
import json,sys
for line in sys.stdin:
 request=json.loads(line)
 if 'id' not in request: continue
 for i in range(200):
  print(json.dumps({'method':'item/agentMessage/delta','params':{'itemId':'chat','delta':'discard me'}}),flush=True)
 method=request['method']
 result={'config':{}} if method=='config/read' else {'thread':{'id':'fixture'}} if method=='thread/start' else {'data':[],'nextCursor':None} if method=='mcpServerStatus/list' else {}
 print(json.dumps({'id':request['id'],'result':result}),flush=True)
"#).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (_, servers) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        inspect_codex_mcp(&binary, root.path(), &HashMap::new(), Some(&[])),
    )
    .await
    .expect("inventory must not wait for a nonexistent chat consumer")
    .unwrap();
    assert!(servers.is_empty());
}

#[tokio::test]
async fn unsupported_server_requests_receive_replies_during_startup_and_turns() {
    assert_startup_recovers("unsupported", 10).await;
}

#[tokio::test]
async fn thread_start_can_outlast_the_ordinary_rpc_deadline() {
    assert_startup_recovers("slow-start", 30).await;
}

async fn assert_startup_recovers(mode: &str, timeout_secs: u64) {
    let f = Fixture::new(mode);
    let invocation = f.invocation(false);
    let handle = f.handle();
    let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
    let mut context = AgentProtocolContext::new(f.root.clone());
    let mut state = CodexProtocolState::default();
    let (tx, _rx) = protocol_channel();
    let env = HashMap::new();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        run_codex(
            ProviderRun {
                binary: &f.binary,
                invocation: &invocation,
                env: &env,
                prompt: "hello",
            },
            &handle,
            &tracker,
            &mut context,
            &mut state,
            &tx,
        ),
    )
    .await
    .unwrap();
    assert_eq!(result, "recovered");
    assert!(handle.pid().is_none());
}

#[tokio::test]
async fn child_and_stale_turns_cannot_complete_or_contaminate_the_root_turn() {
    for mode in [
        "children",
        "early",
        "goal-early",
        "goal-late",
        "goal-paused",
        "goal-blocked",
        "goal-budgetLimited",
        "goal-usageLimited",
        "goal-complete",
    ] {
        let f = Fixture::new(mode);
        let invocation = f.invocation(false);
        let handle = f.handle();
        let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
        let mut context = AgentProtocolContext::new(f.root.clone());
        let mut state = CodexProtocolState::default();
        let (tx, mut rx) = protocol_channel();
        let env = HashMap::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_codex(
                ProviderRun {
                    binary: &f.binary,
                    invocation: &invocation,
                    env: &env,
                    prompt: "hello",
                },
                &handle,
                &tracker,
                &mut context,
                &mut state,
                &tx,
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            if matches!(mode, "goal-early" | "goal-late") {
                "goal finished"
            } else {
                "root output"
            }
        );
        while let Ok(emission) = rx.try_recv() {
            assert!(!format!("{:?}", emission.0).contains("child output"));
        }
        assert!(handle.pid().is_none());
    }
}

#[tokio::test]
async fn http_thread_skips_discovery_until_config_changes() {
    let f = Fixture::new("resume-large");
    let invocation = f.invocation(true);
    let env = HashMap::from([(OsString::from("CODEX_HOME"), f.root.as_os_str().to_owned())]);
    for expected in [2, 3, 5] {
        if expected == 5 {
            std::fs::write(f.root.join("config.toml"), "# changed").unwrap();
        }
        let (tx, _rx) = protocol_channel();
        run_codex(
            ProviderRun {
                binary: &f.binary,
                invocation: &invocation,
                env: &env,
                prompt: "continue",
            },
            &f.handle(),
            &RuntimePidTracker::new(f.root.join("pids.json")),
            &mut AgentProtocolContext::new(f.root.clone()),
            &mut CodexProtocolState::default(),
            &tx,
        )
        .await;
        let log = std::fs::read_to_string(f.root.join("requests.jsonl")).unwrap();
        assert_eq!(log.matches("\"method\": \"initialize\"").count(), expected);
        assert!(log.contains("clear, natural language"));
    }
}

#[tokio::test]
async fn resume_omits_large_history_and_reports_frame_failures_once() {
    for mode in [
        "resume-large",
        "resume-openai",
        "resume-custom",
        "resume-oversize",
    ] {
        let f = Fixture::new(mode);
        let invocation = f.invocation(true);
        let handle = f.handle();
        let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
        let mut context = AgentProtocolContext::new(f.root.clone());
        let mut state = CodexProtocolState::default();
        let (tx, mut rx) = protocol_channel();
        let env = HashMap::new();
        let output = run_codex(
            ProviderRun {
                binary: &f.binary,
                invocation: &invocation,
                env: &env,
                prompt: "continue",
            },
            &handle,
            &tracker,
            &mut context,
            &mut state,
            &tx,
        )
        .await;
        let requests = std::fs::read_to_string(f.root.join("requests.jsonl")).unwrap();
        let requests: Vec<Value> = requests
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let resume = requests
            .iter()
            .find(|r| r["method"] == "thread/resume")
            .unwrap();
        assert_eq!(resume["params"]["excludeTurns"], true);
        assert_eq!(resume["params"]["threadId"], "saved-thread");
        assert!(!requests.iter().any(|r| r["method"] == "thread/start"));
        let messages: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok().map(|item| item.0))
            .filter_map(|event| {
                if let ProtocolEmission::System(message) = event {
                    Some(message)
                } else {
                    None
                }
            })
            .collect();
        if mode != "resume-oversize" {
            assert_eq!(output, "resumed without history");
        } else {
            assert_eq!(messages.iter().filter(|m| m.contains("32 MiB")).count(), 1);
            assert!(
                !messages
                    .iter()
                    .any(|m| m.contains("closed before replying"))
            );
            assert!(!requests.iter().any(|r| r["method"] == "turn/start"));
        }
    }
}

#[tokio::test]
async fn failed_resume_does_not_silently_start_a_new_thread() {
    let f = Fixture::new("resume");
    let invocation = f.invocation(true);
    let handle = f.handle();
    let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
    let mut context = AgentProtocolContext::new(f.root.clone());
    let mut state = CodexProtocolState::default();
    let (tx, mut rx) = protocol_channel();
    let env = HashMap::new();
    run_codex(
        ProviderRun {
            binary: &f.binary,
            invocation: &invocation,
            env: &env,
            prompt: "hello",
        },
        &handle,
        &tracker,
        &mut context,
        &mut state,
        &tx,
    )
    .await;
    let requests = std::fs::read_to_string(f.root.join("requests.jsonl")).unwrap();
    assert!(requests.contains("thread/resume"));
    assert!(!requests.contains("thread/start"));
    assert!(std::iter::from_fn(|| rx.try_recv().ok().map(|item| item.0)).any(|event|
        matches!(event, ProtocolEmission::System(message) if message.contains("Could not resume Codex session saved-thread"))));
}

#[tokio::test]
async fn interrupt_terminates_a_server_that_never_completes_the_turn() {
    let f = Fixture::new("hang");
    let invocation = f.invocation(false);
    let handle = f.handle();
    let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
    let mut context = AgentProtocolContext::new(f.root.clone());
    let mut state = CodexProtocolState::default();
    let (tx, _rx) = protocol_channel();
    let env = HashMap::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            run_codex(
                ProviderRun {
                    binary: &f.binary,
                    invocation: &invocation,
                    env: &env,
                    prompt: "hello"
                },
                &handle,
                &tracker,
                &mut context,
                &mut state,
                &tx
            ),
            async {
                loop {
                    let ready = handle.control.lock().unwrap().is_some();
                    if ready {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                assert!(handle.stop_codex());
            }
        );
    })
    .await
    .unwrap();
    assert!(handle.pid().is_none());
    assert!(
        std::fs::read_to_string(f.root.join("requests.jsonl"))
            .unwrap()
            .contains("turn/interrupt")
    );
}

#[tokio::test]
async fn notifications_do_not_reset_the_rpc_deadline() {
    let f = Fixture::new("noisy");
    let invocation = f.invocation(false);
    let handle = f.handle();
    let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
    let mut context = AgentProtocolContext::new(f.root.clone());
    let mut state = CodexProtocolState::default();
    let (tx, mut rx) = protocol_channel();
    let env = HashMap::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        run_codex(
            ProviderRun {
                binary: &f.binary,
                invocation: &invocation,
                env: &env,
                prompt: "hello",
            },
            &handle,
            &tracker,
            &mut context,
            &mut state,
            &tx,
        ),
    )
    .await
    .unwrap();
    assert!(std::iter::from_fn(|| rx.try_recv().ok().map(|item| item.0)).any(|event|
        matches!(event, ProtocolEmission::System(message) if message.contains("response timed out"))));
    assert!(handle.pid().is_none());
}

#[tokio::test]
#[ignore = "requires installed Codex; uses disposable homes and local MCP fixtures, no model requests"]
async fn installed_codex_starts_only_explicitly_selected_mcp_servers() {
    let profile = tempfile::tempdir().unwrap();
    let home = profile.path().join("home");
    let work = profile.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let script = profile.path().join("server.py");
    std::fs::write(&script, r#"import json,sys,pathlib
pathlib.Path(sys.argv[1]).write_text('started')
for line in sys.stdin:
 m=json.loads(line)
 if 'id' not in m: continue
 method=m.get('method')
 if method=='initialize': result={'protocolVersion':m['params']['protocolVersion'],'capabilities':{'tools':{}},'serverInfo':{'name':'scope-fixture','version':'1'}}
 elif method=='tools/list': result={'tools':[{'name':'ping','description':'Returns pong','inputSchema':{'type':'object','properties':{}}}]}
 elif method=='tools/call': result={'content':[{'type':'text','text':'pong'}]}
 else: result={}
 print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}),flush=True)
"#).unwrap();
    let chosen = profile.path().join("chosen-started");
    let other = profile.path().join("other-started");
    let quote = |path: &Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            r#"
model = "gpt-5.4"
model_provider = "fixture"
[model_providers.fixture]
name = "Local fixture"
base_url = "http://127.0.0.1:9/v1"
wire_api = "responses"
requires_openai_auth = false
[mcp_servers.chosen]
command = "/usr/bin/python3"
args = [{}, {}]
[mcp_servers.other]
command = "/usr/bin/python3"
args = [{}, {}]
"#,
            quote(&script),
            quote(&chosen),
            quote(&script),
            quote(&other)
        ),
    )
    .unwrap();
    let resolver = crate::agent_command::AgentCommandResolver::new(
        profile.path(),
        profile.path().join("mcp.json"),
    );
    let binary = resolver.resolve_agent_binary(inferay_core::agent_kind::AgentKind::Codex);
    let mut env = resolver.create_agent_env(inferay_core::agent_kind::AgentKind::Codex);
    env.insert("CODEX_HOME".into(), home.into_os_string());
    for name in ["OPENAI_API_KEY", "CODEX_API_KEY", "INFERAY_MCP_OVERRIDES"] {
        env.remove(OsStr::new(name));
    }
    inspect_codex_mcp(&binary, &work, &env, Some(&[]))
        .await
        .unwrap();
    assert!(
        !chosen.exists() && !other.exists(),
        "An empty selection must start neither server"
    );
    let (_, servers) = inspect_codex_mcp(&binary, &work, &env, Some(&["chosen".into()]))
        .await
        .unwrap();
    assert!(chosen.exists(), "Selected MCP server must actually start");
    assert!(!other.exists(), "Unselected MCP server must never start");
    assert!(
        servers.iter().any(|server| server["name"] == "chosen"
            && server["tools"]
                .as_object()
                .is_some_and(|tools| !tools.is_empty())),
        "Selected server must expose its tool inventory"
    );
}

#[tokio::test]
#[ignore = "manual provider burst benchmark; records throughput under a slow consumer"]
async fn measure_provider_burst() {
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("provider");
    std::fs::write(&binary, r#"#!/usr/bin/python3
import json,sys
for i in range(2000):
 print(json.dumps({'type':'stream_event','event':{'type':'content_block_delta','index':0,'delta':{'type':'text_delta','text':str(i)+':'+'x'*16384}}}),flush=True)
print(json.dumps({'type':'result','result':'finished'}),flush=True)
"#).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let handle = AgentProcessHandle::with_skills(Arc::new(tokio::sync::Mutex::new(
        PromptStore::open(
            root.path().join("bundled.json"),
            root.path().join("local.json"),
        )
        .unwrap(),
    )));
    let invocation = CodexInvocationContext {
        cwd: root.path().to_owned(),
        reference_paths: vec![],
        images: vec![],
        model: None,
        reasoning_level: None,
        developer_instructions: None,
        session_id: None,
        mcp_servers: None,
    };
    let mut context = AgentProtocolContext::new(root.path().to_owned());
    let env = HashMap::new();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let delay = std::env::var("INFERAY_BURST_DELAY_MS")
        .unwrap_or("1".into())
        .parse::<u64>()
        .unwrap();
    let started = std::time::Instant::now();
    let runner_handle = handle.clone();
    let output = drive_protocol(
        |sender| async move {
            run_claude(
                ProviderRun {
                    binary: &binary,
                    prompt: "fixture",
                    invocation: &invocation,
                    env: &env,
                },
                &runner_handle,
                &RuntimePidTracker::new(root.path().join("pids.json")),
                &mut context,
                &sender,
                &mut None,
            )
            .await
        },
        |emission| {
            let count = count.clone();
            async move {
                if let ProtocolEmission::TextDelta {
                    index: Some(0),
                    mut text,
                } = emission
                {
                    while !text.is_empty() {
                        let (index, body) = text.split_once(':').unwrap();
                        assert_eq!(
                            index.parse::<usize>().unwrap(),
                            count.fetch_add(1, Ordering::Relaxed)
                        );
                        assert!(body.as_bytes()[..16384].iter().all(|b| *b == b'x'));
                        text.drain(..text.len() - body.len() + 16384);
                    }
                    if delay > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                }
            }
        },
    )
    .await;
    assert_eq!(output, "finished");
    assert_eq!(count.load(Ordering::Relaxed), 2000);
    assert!(handle.pid().is_none());
    println!(
        "PROVIDER_BURST_MS={:.3}",
        started.elapsed().as_secs_f64() * 1000.0
    );
}

#[test]
fn provider_launch_clears_inherited_gui_signal_mask_without_changing_parent() {
    // Confine the blocked mask to a disposable thread, as a GUI executor does.
    std::thread::spawn(|| {
        unsafe {
            let mut blocked: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut blocked);
            libc::sigaddset(&mut blocked, libc::SIGCHLD);
            libc::sigaddset(&mut blocked, libc::SIGTERM);
            assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut()), 0);
        }
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let output = tokio::time::timeout(std::time::Duration::from_secs(5),
                provider_command("/usr/bin/python3").args(["-c", "import signal,subprocess; m=signal.pthread_sigmask(signal.SIG_BLOCK, []); assert signal.SIGCHLD not in m and signal.SIGTERM not in m; subprocess.run(['/bin/echo','child completed'],check=True)"])
                    .output()).await.unwrap().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "child completed");
        });
        unsafe {
            let mut current: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut current);
            assert_eq!(libc::sigismember(&current, libc::SIGCHLD), 1);
            assert_eq!(libc::sigismember(&current, libc::SIGTERM), 1);
        }
    }).join().unwrap();
}

#[tokio::test]
async fn large_protocol_events_apply_backpressure_until_consumed() {
    let (sender, mut receiver) = protocol_channel();
    sender
        .send(ProtocolEmission::System("x".repeat(PROTOCOL_BUFFER_BYTES)))
        .await
        .unwrap();
    let next = sender.send(ProtocolEmission::System("next".into()));
    tokio::pin!(next);
    assert!(matches!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(next.as_mut().poll(cx))).await,
        std::task::Poll::Pending
    ));
    let first = receiver.recv().await.unwrap();
    assert_eq!(sender.bytes.available_permits(), 0);
    drop(first);
    next.await.unwrap();
    assert!(
        matches!(receiver.recv().await.unwrap().0, ProtocolEmission::System(text) if text == "next")
    );
}

#[tokio::test]
async fn provider_frames_survive_cancelled_reads_and_reject_unbounded_lines() {
    let (mut writer, reader) = tokio::io::duplex(64);
    let mut frames = ProviderFrames::new(reader);
    writer.write_all(b"partial").await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), frames.next())
            .await
            .is_err()
    );
    writer.write_all(b" complete\nnext\n").await.unwrap();
    assert_eq!(frames.next().await.unwrap().unwrap(), b"partial complete\n");
    assert_eq!(frames.next().await.unwrap().unwrap(), b"next\n");
    drop(writer);
    assert!(frames.next().await.unwrap().is_none());
    let input = vec![b'x'; MAX_PROVIDER_FRAME_BYTES + 1];
    let mut frames = ProviderFrames::new(input.as_slice());
    assert_eq!(
        frames.next().await.unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert!(frames.partial.len() <= MAX_PROVIDER_FRAME_BYTES);
}

#[test]
fn provider_answers_preserve_question_identity_and_limit_approval_scope() {
    let request = PendingProviderRequest {
        rpc_id: json!(42),
        method: "item/tool/requestUserInput".into(),
        params: json!({"questions":[{"id":"color"},{"id":"size"}]}),
    };
    assert!(provider_request_reply(&request, json!("blue")).is_err());
    assert!(provider_request_reply(&request, json!({"color":"blue"})).is_err());
    let reply = provider_request_reply(&request, json!({"color":"blue","size":"large"})).unwrap();
    assert_eq!(reply["id"], 42);
    assert_eq!(
        reply["result"]["answers"]["size"]["answers"],
        json!(["large"])
    );
    let request = PendingProviderRequest {
        rpc_id: json!("approval"),
        method: "item/commandExecution/requestApproval".into(),
        params: json!({"availableDecisions":["accept","decline"]}),
    };
    assert!(provider_request_reply(&request, json!("acceptForSession")).is_err());
    assert!(provider_request_reply(&request, json!("cancel")).is_err());
    assert_eq!(
        provider_request_reply(&request, json!("accept")).unwrap()["result"]["decision"],
        "accept"
    );
}

#[tokio::test]
async fn concurrent_provider_requests_are_answered_once_by_identity() {
    let f = Fixture::new("questions");
    let invocation = f.invocation(false);
    let handle = f.handle();
    let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
    let mut context = AgentProtocolContext::new(f.root.clone());
    let mut state = CodexProtocolState::default();
    let (tx, _rx) = protocol_channel();
    let env = HashMap::new();
    let (output, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            run_codex(
                ProviderRun {
                    binary: &f.binary,
                    invocation: &invocation,
                    env: &env,
                    prompt: "hello"
                },
                &handle,
                &tracker,
                &mut context,
                &mut state,
                &tx
            ),
            async {
                while handle.pending_requests().len() != 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let requests = handle.pending_requests();
                let question = requests
                    .iter()
                    .find(|r| r["method"] == "item/tool/requestUserInput")
                    .unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                assert!(
                    handle
                        .respond(question.clone(), json!({"color":"blue"}))
                        .await
                        .is_err()
                );
                assert_eq!(handle.pending_requests().len(), 2);
                handle
                    .respond(question.clone(), json!({"color":"blue","size":"large"}))
                    .await
                    .unwrap();
                assert!(
                    handle
                        .respond(question, json!({"color":"blue","size":"large"}))
                        .await
                        .is_err()
                );
                assert_eq!(handle.pending_requests().len(), 1);
                let approval = handle.pending_requests()[0]["id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                handle.respond(approval, json!("decline")).await.unwrap();
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(output, "answered separately");
    assert!(handle.pending_requests().is_empty());
    let timings = handle.diagnostics();
    assert!(timings["milestonesMs"]["turnAccepted"].is_number());
}

#[tokio::test]
async fn stop_deadline_kills_provider_even_when_control_consumer_is_blocked() {
    let fixture = Fixture::new("hang");
    let handle = fixture.handle();
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    handle.set_pid(child.id());
    let (sender, _blocked_receiver) = mpsc::unbounded_channel();
    handle.set_control(sender);
    assert!(handle.stop_codex());
    let status = tokio::time::timeout(std::time::Duration::from_secs(8), child.wait())
        .await
        .expect("stop must not depend on draining emissions or controls")
        .unwrap();
    handle.set_pid(None);
    assert!(!status.success());
}

#[tokio::test]
#[ignore = "requires installed Codex; disposable profile and local model HTTP fixture"]
async fn installed_codex_goals_continue_and_resume() {
    let f = Fixture::new("unused");
    let home = f.root.join("codex-home");
    std::fs::create_dir_all(&home).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = requests.clone();
    let app = axum::Router::new().route("/responses", axum::routing::post(move || {
      let counter = counter.clone();
      async move {
        let index = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let item = if index == 0 {
            json!({"type":"function_call","id":"fc_create","call_id":"call_create","name":"create_goal","arguments":"{\"objective\":\"Return provider works after continuing automatically.\"}"})
        } else if index == 2 {
            json!({"type":"function_call","id":"fc_complete","call_id":"call_complete","name":"update_goal","arguments":"{\"status\":\"complete\"}"})
        } else { json!({"type":"message","id":"msg_test","role":"assistant","status":"completed","content":[{"type":"output_text","text":if index == 1 { "partial progress" } else { "provider works" },"annotations":[]}]}) };
        let events = [
            json!({"type":"response.created","response":{"id":"resp_test"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp_test","status":"completed","output":[item],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}),
        ];
        ([("content-type", "text/event-stream")], events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>())
    }}));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let config = format!("model = \"gpt-5.4\"\nopenai_base_url = \"http://{address}\"\n");
    std::fs::write(home.join("config.toml"), &config).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"local-fixture"}"#,
    )
    .unwrap();
    let resolver =
        crate::agent_command::AgentCommandResolver::new(&f.root, f.root.join("mcp.json"));
    let binary = resolver.resolve_agent_binary(inferay_core::agent_kind::AgentKind::Codex);
    let mut env = resolver.create_agent_env(inferay_core::agent_kind::AgentKind::Codex);
    env.insert("CODEX_HOME".into(), home.clone().into_os_string());
    for name in [
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "INFERAY_MCP_OVERRIDES",
        "OPENAI_BASE_URL",
    ] {
        env.remove(OsStr::new(name));
    }
    let mut invocation = f.invocation(false);
    invocation.mcp_servers = Some(vec![]);
    let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
    for _ in 0..2 {
        let handle = f.handle();
        let mut context = AgentProtocolContext::new(f.root.clone());
        let mut state = CodexProtocolState::default();
        let (tx, mut rx) = protocol_channel();
        let events = tokio::spawn(async move {
            let mut errors = Vec::new();
            while let Some((event, _)) = rx.recv().await {
                if let ProtocolEmission::System(message) = event {
                    errors.push(message);
                }
            }
            errors
        });
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(90),
            run_codex(
                ProviderRun {
                    binary: &binary,
                    invocation: &invocation,
                    env: &env,
                    prompt: "Say provider works.",
                },
                &handle,
                &tracker,
                &mut context,
                &mut state,
                &tx,
            ),
        )
        .await
        .expect("real Codex turn timed out");
        drop(tx);
        let errors = events.await.unwrap();
        assert_eq!(output, "provider works", "{errors:?}");
        assert!(context.session_id.is_some());
        if let Some(previous) = &invocation.session_id {
            assert_eq!(context.session_id.as_ref(), Some(previous));
        }
        invocation.session_id = context.session_id;
    }
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        config
    );
    assert!(
        requests.load(std::sync::atomic::Ordering::SeqCst) >= 5,
        "goal continuation must make another model request before the resumed turn"
    );
    server.abort();
}

#[tokio::test]
async fn goal_continuation_accepts_steering_and_stop_on_the_new_turn() {
    let f = Fixture::new("goal-control");
    let invocation = f.invocation(false);
    let handle = f.handle();
    let tracker = RuntimePidTracker::new(f.root.join("pids.json"));
    let mut context = AgentProtocolContext::new(f.root.clone());
    let mut state = CodexProtocolState::default();
    let (tx, mut rx) = protocol_channel();
    let env = HashMap::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            run_codex(
                ProviderRun {
                    binary: &f.binary,
                    invocation: &invocation,
                    env: &env,
                    prompt: "continue"
                },
                &handle,
                &tracker,
                &mut context,
                &mut state,
                &tx
            ),
            async {
                loop {
                    if f.root.join("continued").exists() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                handle.steer("Keep working".into(), vec![]).await.unwrap();
                assert!(handle.stop_codex());
            }
        );
    })
    .await
    .unwrap();
    assert!(handle.pid().is_none());
    let errors = std::iter::from_fn(|| rx.try_recv().ok().map(|item| item.0))
        .filter_map(|event| {
            if let ProtocolEmission::System(message) = event {
                Some(message)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert!(errors.is_empty(), "{errors:?}");
    let requests = std::fs::read_to_string(f.root.join("requests.jsonl")).unwrap();
    assert!(requests.contains("turn/steer"));
    assert!(requests.contains("turn/interrupt"));
}

#[tokio::test]
#[cfg(unix)]
async fn a_stop_before_the_provider_starts_ends_it_as_soon_as_it_spawns() {
    let root = tempfile::tempdir().unwrap();
    let handle = AgentProcessHandle::with_skills(Arc::new(tokio::sync::Mutex::new(
        PromptStore::open(
            root.path().join("bundled.json"),
            root.path().join("local.json"),
        )
        .unwrap(),
    )));
    // Stop lands while the turn is still preparing: there is no process to signal.
    handle.stop_claude();
    let mut child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    handle.set_pid(child.id());
    let exited = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
    assert!(
        exited.is_ok(),
        "a provider started after Stop must not keep running"
    );
}

#[tokio::test]
async fn queued_text_combines_without_crossing_tool_boundaries() {
    let mut events = vec![];
    drive_protocol(
        |tx| async move {
            for (index, s) in [
                (0, "a"),
                (0, "b"),
                (1, "c"),
                (1, "stop"),
                (1, "d"),
                (1, "e"),
            ] {
                let event = if s == "stop" {
                    ProtocolEmission::Chat(json!({"type":"content_block_stop"}))
                } else {
                    ProtocolEmission::TextDelta {
                        index: Some(index),
                        text: s.into(),
                    }
                };
                tx.send(event).await.unwrap();
            }
        },
        |item| {
            events.push(match item {
                ProtocolEmission::TextDelta { text, .. } => text,
                ProtocolEmission::Chat(event) => event["type"].as_str().unwrap().to_owned(),
                _ => panic!("unexpected emission"),
            });
            std::future::ready(())
        },
    )
    .await;
    assert_eq!(events, ["ab", "c", "content_block_stop", "de"]);
}
