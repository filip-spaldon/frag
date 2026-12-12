use crate::crew::driver::test_support::{fixture, next, turn};

const ACP: &str = r#"
import json, sys
def read(method):
    msg = json.loads(input())
    assert msg.get('method') == method and msg['jsonrpc'] == '2.0', msg
    return msg
def send(msg): print(json.dumps(dict(jsonrpc='2.0', **msg)), flush=True)
def reply(msg, result): send(dict(id=msg['id'], result=result))
with open(sys.argv[1]) as recorded:
    init = json.loads(recorded.readline())['receive']['result']
reply(read('initialize'), init)
new = read('session/new')
assert new['params']['mcpServers'][0]['name'] == 'frag'
options = {'model':'gemini-4-neon', 'thought_level':'high', 'mode':'default'}
def config():
    return [dict(id=key, currentValue=value) for key,value in options.items()]
reply(new, {'sessionId':'<session>', 'configOptions':config()})
if sys.argv[3] == 'parser': sys.exit()
for key, value in [('model','gemini-4-hydrogen'), ('thought_level','low'), ('mode','plan')]:
    req=read('session/set_config_option')
    assert req['params'] == dict(sessionId='<session>', configId=key, value=value)
    options[key] = value
    reply(req, {'configOptions':config()})
prompt = read('session/prompt')
assert prompt['params']['prompt'][0]['text'] == 'role instructions\n\nseed and prompt'
send(dict(id='perm',method='session/request_permission',params=dict(sessionId='<session>',
          toolCall=dict(toolCallId='t', title='Read file'),
          options=[dict(optionId='allow-1',kind='allow_once'),dict(optionId='deny-1',kind='reject_once')])))
assert read(None)['result'] == {'outcome':{'outcome':'selected','optionId':'deny-1'}}
assert read('session/cancel')['params']['sessionId'] == '<session>'
def replay(prompt):
    with open(sys.argv[2]) as recorded:
        for line in recorded:
            frame=json.loads(line)
            if 'id' in frame: frame['id']=prompt['id']
            print(json.dumps(frame), flush=True)
replay(prompt)
req=read('session/set_config_option')
assert req['params']['configId']=='model' and req['params']['value']=='gemini-4-carbon'
options['model']='gemini-4-carbon'
reply(req, {'configOptions':config()})
prompt = read('session/prompt')
assert prompt['params']['prompt'][0]['text'] == 'another turn'
replay(prompt)
"#;

fn test_driver(parser: bool) -> Result<AgyDriver> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", ACP]).args(["agy-acp-init.jsonl", "agy-acp-live-turn.jsonl"]
        .map(|name| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crew").join(name)));
    cmd.arg(if parser { "parser" } else { "driver" });
    let options = if parser { vec![] } else { vec![
        ("model", "gemini-4-hydrogen".into()), ("thought_level", "low".into()), ("mode", "plan".into())
    ] };
    AgyDriver::spawn(&mut cmd, AcpSetup { cwd: "/fixture".into(), mcp_servers: json!([{"name":"frag"}]),
        options, preamble: "role instructions".into() }, "low".into())
}

#[test]
fn parses_recorded_acp_reply_and_usage() -> Result<()> {
    let mut driver = test_driver(true)?;
    driver.active = Some(90);
    for line in fixture("agy-acp-live-turn.jsonl").lines() { driver.frame(serde_json::from_str(line)?)?; }
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Ready { .. })));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TextDelta(text)) if text == "READY"));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Usage { input: 9287, output: 27 })));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TurnDone { text, .. }) if text == "READY"));
    Ok(())
}

#[test]
fn parses_recorded_acp_edit_location() -> Result<()> {
    let mut driver = test_driver(true)?;
    driver.active = Some(90);
    driver.frame(serde_json::from_str(&fixture("agy-acp-edit-live.jsonl"))?)?;
    assert!(driver.events.iter().any(|event| matches!(event,
        DriverEvent::FileChange { path, patch: None, kind: None, .. } if path == "/fixture/README.md")));
    Ok(())
}

#[test]
fn agy_child_checks_setup_controls_and_fresh_seed() -> Result<()> {
    let mut driver = test_driver(false)?;
    driver.send(turn("seed and prompt"))?;
    assert!(!driver.steer("wait")?);
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == "perm"));
    driver.answer("perm".into(), Answer::Permission(false))?;
    driver.interrupt()?;
    assert!(matches!(next(&mut driver)?, DriverEvent::TextDelta(_)));
    assert!(matches!(next(&mut driver)?, DriverEvent::Usage { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    assert_eq!(driver.set_model("gemini-4-carbon-low", Some("low"))?, Applied::Now);
    driver.send(turn("another turn"))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::TextDelta(_)));
    assert!(matches!(next(&mut driver)?, DriverEvent::Usage { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Exited { code: Some(0), .. }));
    Box::new(driver).shutdown()
}
