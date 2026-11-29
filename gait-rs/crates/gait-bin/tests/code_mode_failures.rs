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

#[test]
#[serial]
fn a_code_script_gets_grep_cwd_and_timeout_failures_as_errors() {
    let script = r#"
const out = {};
for (const [name, call] of [
  ["grep", () => gait.gait.grep({pattern: "("})],
  ["cwd", () => gait.gait.shell({cmd: "touch ran", reason: "t", cwd: "nope"})],
  ["timeout", () => gait.gait.shell({cmd: "echo partial-line; sleep 30", reason: "t"})],
]) {
  try {
    const v = await call();
    await gait.gait.write({file_path: "wrote-" + name + ".txt", content: String(v)});
    out[name] = "resolved";
  } catch (e) {
    out[name] = "rejected: " + e.message;
  }
}
out.nonzero = await gait.gait.shell({cmd: "echo out; exit 3", reason: "t"});
out.nomatch = await gait.gait.grep({pattern: "absent-zzz"});
await gait.gait.write({file_path: "out.json", content: JSON.stringify(out)});
return "ok";
"#;
    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd":"printf 'needle\n' > a.txt","reason":"prepare"}).to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    plan.insert(
        (Role::Parent, 2),
        Reply::Tool("grep", serde_json::json!({"pattern":"("}).to_string()),
    );
    plan.insert(
        (Role::Parent, 3),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd":"touch ran","reason":"t","cwd":"nope"}).to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 4),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd":"echo partial-line; sleep 30","reason":"t"}).to_string(),
        ),
    );
    plan.insert((Role::Parent, 5), Reply::Text("done"));

    let mut run = Run::start_with_config(plan, "shell_timeout_secs", "1");
    let exit = run.finish_within(Duration::from_secs(180));
    let details = || context(&run);
    assert_eq!(exit, 0, "exit code was {exit}; {}", details());

    let newest = |step| {
        run.tool_results(Role::Parent, step)
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter_map(|message| {
                message
                    .get("content")
                    .and_then(|x| x.as_str())
                    .map(|x| serde_json::from_str::<String>(x).unwrap_or_else(|_| x.to_owned()))
            })
            .next_back()
            .unwrap_or_default()
    };
    let grep = newest(3);
    let cwd = newest(4);
    let timeout = newest(5);
    assert_eq!(
        replace_variables(&grep, &run),
        "\n[grep error: Invalid regex pattern: regex parse error:\n    (\n    ^\nerror: unclosed group]\n\n\n[full output: <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/grep.txt (91 bytes)]",
        "grep tool text was {grep:?}; {}",
        details()
    );
    assert_eq!(
        replace_variables(&cwd, &run),
        "cd: no such directory: nope\n{\"exit_code\":1.0,\"output\":\"cd: no such directory: nope\"}\n\n[full output: <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/shell.txt (56 bytes)]",
        "cwd tool text was {cwd:?}; {}",
        details()
    );
    assert_eq!(
        replace_variables(&timeout, &run),
        "[shell: killed after 1s — command exceeded the configured timeout. If this command is expected to run long, re-run with detached:true to run it as a background process; partial output (if any) at <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/shell.txt] [cwd: <CODE_DIR>]\npartial-line\n\n\n[full output: <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/shell.txt (13 bytes)]",
        "timeout tool text was {timeout:?}; {}",
        details()
    );

    let out: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run.code.join("out.json")).unwrap()).unwrap();
    eprintln!("nonzero={:?} nomatch={:?}", out["nonzero"], out["nomatch"]);
    assert_eq!(out["nonzero"], "out\n", "nonzero was {:?}", out["nonzero"]);
    assert_eq!(
        out["nomatch"], "No files found",
        "nomatch was {:?}",
        out["nomatch"]
    );
    assert!(
        out["grep"].as_str().unwrap().starts_with("rejected: "),
        "actual: {:?}",
        out["grep"]
    );
    assert!(
        out["cwd"].as_str().unwrap().starts_with("rejected: "),
        "actual: {:?}",
        out["cwd"]
    );
    assert!(
        out["timeout"].as_str().unwrap().starts_with("rejected: "),
        "actual: {:?}",
        out["timeout"]
    );
    assert!(out["grep"]
        .as_str()
        .unwrap()
        .contains("[grep error: Invalid regex pattern"));
    assert!(out["cwd"]
        .as_str()
        .unwrap()
        .contains("cd: no such directory: nope"));
    assert!(
        out["timeout"]
            .as_str()
            .unwrap()
            .contains("[shell: killed after 1s")
            && out["timeout"].as_str().unwrap().contains("[exit 124]")
            && out["timeout"].as_str().unwrap().contains("partial-line")
    );
    for name in [
        "wrote-grep.txt",
        "wrote-cwd.txt",
        "wrote-timeout.txt",
        "ran",
    ] {
        assert!(
            !run.code.join(name).exists(),
            "{} unexpectedly exists",
            name
        );
    }
}

fn replace_variables(text: &str, run: &Run) -> String {
    let mut result = text.replace(run.code.to_str().unwrap(), "<CODE_DIR>");
    result = result.replace(run.gd.to_str().unwrap(), "<GAIT_DIR>");

    for (marker, replacement) in [
        ("/.active/", "<SESSION_ID>"),
        ("/outputs/tools/", "<OUTPUT_ID>"),
    ] {
        let mut search_from = 0;
        while let Some(marker_start) = result[search_from..].find(marker) {
            let component_start = search_from + marker_start + marker.len();
            let Some(component_len) = result[component_start..].find('/') else {
                break;
            };
            result.replace_range(
                component_start..component_start + component_len,
                replacement,
            );
            search_from = component_start + replacement.len();
        }
    }
    result
}
