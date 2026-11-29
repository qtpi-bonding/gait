#![cfg(all(target_os = "linux", feature = "full"))]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use serial_test::serial;

use super::subagent_run::{context, Reply, Role, Run};

#[test]
#[serial]
fn a_code_script_gets_failed_tool_calls_as_errors() {
    let step1 = r#"
let read;
try {
  const s = await gait.gait.read({file_path: "locked.txt"});
  await gait.gait.write({file_path: "locked.txt", content: "CHANGED " + s});
  read = "value";
} catch (e) {
  read = "rejected";
}
return "read=" + read;
"#;
    let step2 = r#"
const r = await Promise.allSettled([
  gait.gait.write({file_path: "locked.txt/child", content: "nope"}),
  gait.gait.write({file_path: "adir", content: "nope"}),
  gait.gait.read({file_path: "in.txt"}),
  gait.gait.write({file_path: "ok.txt", content: "hello\n"}),
]);
const write = r[0].status === "rejected" ? "rejected" : r[0].value;
const dir = r[1].status === "rejected" ? "rejected" : r[1].value;
const ok = r[2].status === "fulfilled" && r[2].value.includes("hello");
const saved = r[3].status === "fulfilled";
return "write=" + write + " dir=" + dir + " ok=" + ok + " saved=" + saved;
"#;

    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool(
            "shell",
            serde_json::json!({
                "cmd": "printf 'original\n' > locked.txt && chmod 200 locked.txt && mkdir adir && printf 'hello\n' > in.txt",
                "reason": "prepare test files"
            })
            .to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool("code", serde_json::json!({"source": step1}).to_string()),
    );
    plan.insert(
        (Role::Parent, 2),
        Reply::Tool("code", serde_json::json!({"source": step2}).to_string()),
    );
    plan.insert(
        (Role::Parent, 3),
        Reply::Tool(
            "read",
            serde_json::json!({"file_path": "locked.txt"}).to_string(),
        ),
    );
    plan.insert((Role::Parent, 4), Reply::Text("done"));

    let mut run = Run::start(plan);
    let exit = run.finish_within(Duration::from_secs(180));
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

    let step1 = run.tool_results(Role::Parent, 2);
    assert!(
        step1.contains("read=rejected"),
        "step 2 tool results were {step1}; stderr and requests:\n{}",
        details()
    );

    let step2 = run.tool_results(Role::Parent, 3);
    assert!(
        step2.contains("write=rejected dir=rejected ok=true saved=true"),
        "step 3 tool results were {step2}; stderr and requests:\n{}",
        details()
    );

    assert_eq!(
        fs::read_to_string(run.code.join("ok.txt")).unwrap(),
        "hello\n",
        "ok.txt content was wrong; tool results and stderr:\n{}",
        details()
    );

    let step4 = run.tool_results(Role::Parent, 4);
    let newest = step4
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter_map(|message| {
            message
                .get("content")
                .and_then(|content| content.as_str())
                .map(|content| {
                    serde_json::from_str::<String>(content).unwrap_or_else(|_| content.to_owned())
                })
        })
        .next_back()
        .unwrap_or_default();
    assert!(
        newest.starts_with("error:"),
        "newest step 4 tool content was {newest:?}; raw tool results and stderr:\n{}",
        details()
    );
}
