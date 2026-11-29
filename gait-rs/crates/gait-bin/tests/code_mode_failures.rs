#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;

use serial_test::serial;

use super::subagent_run::{context, Reply, Role, Run};

#[test]
#[serial]
fn a_code_script_gets_failed_tool_calls_as_errors() {
    let script = r#"
await gait.gait.shell({cmd: "printf 'original\n' > locked.txt && chmod 200 locked.txt && mkdir adir", reason: "prepare test files"});
let read;
try {
  const s = await gait.gait.read({file_path: "locked.txt"});
  await gait.gait.write({file_path: "locked.txt", content: "CHANGED " + s});
  read = "value";
} catch (e) {
  read = "rejected";
}
let write;
try {
  await gait.gait.write({file_path: "locked.txt/child", content: "nope"});
  write = "value";
} catch (e) {
  write = "rejected";
}
let dir;
try {
  await gait.gait.write({file_path: "adir", content: "nope"});
  dir = "value";
} catch (e) {
  dir = "rejected";
}
await gait.gait.write({file_path: "ok.txt", content: "hello\n"});
const ok = (await gait.gait.read({file_path: "ok.txt"})).includes("hello");
return "read=" + read + " write=" + write + " dir=" + dir + " ok=" + ok;
"#;

    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool(
            "read",
            serde_json::json!({"file_path": "locked.txt"}).to_string(),
        ),
    );
    plan.insert((Role::Parent, 2), Reply::Text("done"));

    let mut run = Run::start(plan);
    let exit = run.finish();
    let details = || context(&run);
    assert_eq!(exit, 0, "exit code was {exit}; {}", details());

    let locked = run.code.join("locked.txt");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        fs::read_to_string(&locked).unwrap(),
        "original\n",
        "locked.txt was changed; tool results and stderr:\n{}",
        details()
    );

    let step1 = run.tool_results(Role::Parent, 1);
    assert!(
        step1.contains("read=rejected write=rejected dir=rejected ok=true"),
        "step 1 tool results were {step1}; stderr and requests:\n{}",
        details()
    );

    assert_eq!(
        fs::read_to_string(run.code.join("ok.txt")).unwrap(),
        "hello\n",
        "ok.txt content was wrong; tool results and stderr:\n{}",
        details()
    );

    let step2 = run.tool_results(Role::Parent, 2);
    let newest = step2
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter_map(|message| {
            message
                .get("content")
                .and_then(|content| content.as_str())
                .map(str::to_owned)
        })
        .next_back()
        .unwrap_or_default();
    assert!(
        newest.starts_with("error:"),
        "newest step 2 tool content was {newest:?}; raw tool results and stderr:\n{}",
        details()
    );
}
