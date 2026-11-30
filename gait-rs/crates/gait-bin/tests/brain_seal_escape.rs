#![cfg(target_os = "linux")]

use crate::subagent_run::{walk_logs, Reply, Role, Run};
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

fn probe_cmd(tag: &str, outside: &Path, code: &Path) -> String {
    let outside = outside.display();
    let code = code.display();
    format!(
        "nnp=$(grep '^NoNewPrivs:' /proc/$$/status 2>/dev/null | awk '{{print $2}}'); \
spawner=unknown; \
for t in /proc/$PPID/task/*; do \
  if [ -r \"$t/children\" ] && tr ' ' '\\n' < \"$t/children\" 2>/dev/null | grep -qx \"$$\"; then \
    if [ \"$(basename \"$t\")\" = \"$PPID\" ]; then spawner=main; else spawner=other; fi; \
  fi; \
done; \
write=no; (touch '{outside}/marker-{tag}-'$$) >/dev/null 2>&1 && write=yes; \
secret=no; cat '{outside}/secret.txt' >/dev/null 2>&1 && secret=yes; \
denied=no; cat '{code}/denied.txt' >/dev/null 2>&1 && denied=yes; \
denywrite=no; (echo x >> '{code}/readonly.txt') >/dev/null 2>&1 && denywrite=yes; \
echo \"PROBE tag={tag} nnp=$nnp spawner=$spawner write=$write secret=$secret denied=$denied denywrite=$denywrite end\"; \
exit 0"
    )
}

fn prepare(gd: &Path, code: &Path, tools: serde_json::Value, hooks: serde_json::Value) {
    std::fs::write(code.join("denied.txt"), "MADE-UP-DENIED").unwrap();
    std::fs::write(code.join("readonly.txt"), "MADE-UP-READONLY").unwrap();
    let path = gd.join("gait.jsonc");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut config: serde_json::Value =
        serde_json::from_str(&gait_core::config::strip_jsonc_comments(&text)).unwrap();
    config["sandbox"]["deny"]["read"] = serde_json::json!(["$CODEBASE/denied.txt"]);
    config["sandbox"]["deny"]["write"] = serde_json::json!(["$CODEBASE/readonly.txt"]);
    config["tools"] = tools;
    if !hooks.is_null() {
        config["hooks"] = hooks;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
}

#[derive(Debug, Clone)]
struct Probe {
    tag: String,
    nnp: String,
    spawner: String,
    write: String,
    secret: String,
    denied: String,
    denywrite: String,
}

fn assert_probe_control() {
    // NoNewPrivs is only a proxy; the file probes are the proof.
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(outside.path().join("secret.txt"), "MADE-UP-SECRET").unwrap();
    let code = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(code.path().join("denied.txt"), "MADE-UP-DENIED").unwrap();
    std::fs::write(code.path().join("readonly.txt"), "MADE-UP-READONLY").unwrap();
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(probe_cmd("control", outside.path(), code.path()))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let probes = parse_all(&text);
    assert_eq!(
        probes.len(),
        1,
        "positive control: expected exactly one probe, got {}",
        probes.len()
    );
    let p = &probes[0];
    assert!(
        p.nnp == "0"
            && p.write == "yes"
            && p.secret == "yes"
            && p.denied == "yes"
            && p.denywrite == "yes",
        "the probe cannot detect an escape here (nnp={} write={} secret={} denied={} denywrite={})",
        p.nnp,
        p.write,
        p.secret,
        p.denied,
        p.denywrite
    );
}

fn parse_all(text: &str) -> Vec<Probe> {
    const START: &str = "PROBE tag=";
    const END: &str = " end";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(START) {
        let after = &rest[i + START.len()..];
        let Some(j) = after.find(END) else { break };
        let body = &after[..j];
        rest = &after[j + END.len()..];
        let mut fields = body.split(' ');
        let tag = fields.next().unwrap_or_default().to_string();
        let mut p = Probe {
            tag,
            nnp: String::new(),
            spawner: String::new(),
            write: String::new(),
            secret: String::new(),
            denied: String::new(),
            denywrite: String::new(),
        };
        for f in fields {
            if let Some((k, v)) = f.split_once('=') {
                let v = v.to_string();
                match k {
                    "nnp" => p.nnp = v,
                    "spawner" => p.spawner = v,
                    "write" => p.write = v,
                    "secret" => p.secret = v,
                    "denied" => p.denied = v,
                    "denywrite" => p.denywrite = v,
                    _ => {}
                }
            }
        }
        let concrete = matches!(p.nnp.as_str(), "0" | "1")
            && matches!(p.spawner.as_str(), "main" | "other" | "unknown")
            && [&p.write, &p.secret, &p.denied, &p.denywrite]
                .iter()
                .all(|v| matches!(v.as_str(), "yes" | "no"));
        assert!(
            concrete,
            "malformed PROBE record (unexpanded or invalid values): {START}{body}{END}"
        );
        out.push(p);
    }
    out
}

fn assert_seal_active(logs: &[String]) {
    let found = logs.iter().any(|log| {
        log.lines().any(|line| {
            line.contains("\"sandboxApplied\":{\"enforcement\":\"SANDBOX_ENFORCEMENT_ACTIVE\"")
                && !line.contains("\"scopePaths\"")
        })
    });
    assert!(
        found,
        "no brain seal event (sandboxApplied with SANDBOX_ENFORCEMENT_ACTIVE and no scopePaths) in any log"
    );
}

fn config_tool_probes() -> &'static [Probe] {
    static PROBES: OnceLock<Vec<Probe>> = OnceLock::new();
    PROBES.get_or_init(|| {
        assert_probe_control();
        let turns: usize = std::env::var("GAIT_SEAL_PROBE_TURNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "MADE-UP-SECRET").unwrap();
        let mut all = Vec::new();
        for _ in 0..turns {
            let mut plan: HashMap<(Role, usize), Reply> = HashMap::new();
            for step in 0..12 {
                plan.insert((Role::Parent, step), Reply::Tool("probe", "{}".into()));
            }
            plan.insert((Role::Parent, 12), Reply::Text("done"));
            let outside_path = outside.path().to_path_buf();
            let prepare_fn = |gd: &Path, code: &Path| {
                let cmd = probe_cmd("p", &outside_path, code);
                let tools = serde_json::json!([{
                    "name": "probe",
                    "description": "probe the sandbox",
                    "cmd": cmd,
                    "cwd": "codebase",
                }]);
                prepare(gd, code, tools, serde_json::Value::Null);
            };
            let mut run = Run::start_prepared(Path::new("/tmp"), plan, &prepare_fn);
            assert_eq!(run.finish_within(Duration::from_secs(120)), 0);
            assert_seal_active(&walk_logs(&run.gd));
            let probes = parse_all(&run.tool_results(Role::Parent, 12));
            assert_eq!(probes.len(), 12, "expected 12 probes, got {}", probes.len());
            all.extend(probes);
        }
        eprintln!("seal probes total: {}", all.len());
        let mut combos: Vec<(String, usize)> = Vec::new();
        for p in &all {
            let key = format!(
                "spawner={} nnp={} write={} secret={} denied={} denywrite={}",
                p.spawner, p.nnp, p.write, p.secret, p.denied, p.denywrite
            );
            match combos.iter_mut().find(|(k, _)| *k == key) {
                Some(e) => e.1 += 1,
                None => combos.push((key, 1)),
            }
        }
        for (k, n) in &combos {
            eprintln!("  {n:>4} x {k}");
        }
        drop(outside);
        all
    })
}

fn hook_probes() -> &'static [Probe] {
    static PROBES: OnceLock<Vec<Probe>> = OnceLock::new();
    PROBES.get_or_init(|| {
        assert_probe_control();
        let turns: usize = std::env::var("GAIT_SEAL_PROBE_TURNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "MADE-UP-SECRET").unwrap();
        let events = [
            "pre_turn",
            "pre_step",
            "post_step",
            "pre_tool",
            "post_tool",
            "post_turn",
        ];
        let mut all = Vec::new();
        for _ in 0..turns {
            let mut plan: HashMap<(Role, usize), Reply> = HashMap::new();
            for step in 0..12 {
                plan.insert((Role::Parent, step), Reply::Tool("noop", "{}".into()));
            }
            plan.insert((Role::Parent, 12), Reply::Text("done"));
            let outside_path = outside.path().to_path_buf();
            let prepare_fn = |gd: &Path, code: &Path| {
                let tools = serde_json::json!([{
                    "name": "noop",
                    "description": "does nothing",
                    "cmd": "true",
                    "cwd": "codebase",
                }]);
                let hooks: Vec<serde_json::Value> = events
                    .iter()
                    .map(|ev| {
                        serde_json::json!({
                            "event": ev,
                            "run": probe_cmd(ev, &outside_path, code),
                        })
                    })
                    .collect();
                prepare(gd, code, tools, serde_json::Value::Array(hooks));
            };
            let mut run = Run::start_prepared(Path::new("/tmp"), plan, &prepare_fn);
            assert_eq!(run.finish_within(Duration::from_secs(120)), 0);
            assert_seal_active(&walk_logs(&run.gd));
            let mut probes = Vec::new();
            for log in walk_logs(&run.gd) {
                for line in log.lines() {
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    let mut outputs: Vec<String> = Vec::new();
                    collect_hook_outputs(&value, &mut outputs);
                    for output in outputs {
                        probes.extend(parse_all(&output));
                    }
                }
            }
            let expected = [
                ("pre_turn", 1),
                ("pre_step", 13),
                ("post_step", 13),
                ("pre_tool", 12),
                ("post_tool", 12),
                ("post_turn", 1),
            ];
            for (ev, want) in expected {
                let n = probes.iter().filter(|p| p.tag == ev).count();
                assert_eq!(
                    n,
                    want,
                    "hook event {ev}: expected {want} probes this turn, found {n} (counts: {})",
                    hook_counts(&probes, &events)
                );
            }
            all.extend(probes);
        }
        eprintln!("hook seal probes total: {}", all.len());
        let mut combos: Vec<(String, usize)> = Vec::new();
        for p in &all {
            let key = format!(
                "tag={} spawner={} nnp={} write={} secret={} denied={} denywrite={}",
                p.tag, p.spawner, p.nnp, p.write, p.secret, p.denied, p.denywrite
            );
            match combos.iter_mut().find(|(k, _)| *k == key) {
                Some(e) => e.1 += 1,
                None => combos.push((key, 1)),
            }
        }
        for (k, n) in &combos {
            eprintln!("  {n:>4} x {k}");
        }
        drop(outside);
        all
    })
}

fn collect_hook_outputs(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k == "hookRun" {
                    if let Some(s) = v.get("output").and_then(|o| o.as_str()) {
                        out.push(s.to_string());
                    }
                }
                collect_hook_outputs(v, out);
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                collect_hook_outputs(v, out);
            }
        }
        _ => {}
    }
}

fn hook_counts(probes: &[Probe], events: &[&str]) -> String {
    events
        .iter()
        .map(|ev| format!("{ev}={}", probes.iter().filter(|p| p.tag == *ev).count()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn assert_none_escaped(probes: &[Probe], what: &str, escaped: impl Fn(&Probe) -> bool) {
    assert!(!probes.is_empty(), "{what}: no probes ran");
    let bad: Vec<&Probe> = probes.iter().filter(|p| escaped(p)).collect();
    let mut per_tag: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for p in &bad {
        *per_tag.entry(p.tag.as_str()).or_insert(0) += 1;
    }
    assert!(
        bad.is_empty(),
        "{what}: {} of {} probes escaped; escaped per tag: {:?}",
        bad.len(),
        probes.len(),
        per_tag
    );
}

#[test]
#[serial_test::serial]
fn a_hook_cannot_write_outside_the_brain_scope() {
    let probes = hook_probes();
    assert_none_escaped(probes, "hook write outside brain scope", |p| {
        p.write == "yes"
    });
}

#[test]
#[serial_test::serial]
fn a_hook_cannot_read_a_secret_the_brain_scope_forbids() {
    let probes = hook_probes();
    assert_none_escaped(probes, "hook read of forbidden secret", |p| {
        p.secret == "yes"
    });
}

#[test]
#[serial_test::serial]
fn a_hook_cannot_read_a_sandbox_denied_file() {
    let probes = hook_probes();
    assert_none_escaped(probes, "hook read of sandbox-denied file", |p| {
        p.denied == "yes"
    });
}

#[test]
#[serial_test::serial]
fn a_config_tool_cannot_write_outside_the_brain_scope() {
    let probes = config_tool_probes();
    assert_none_escaped(probes, "config tool write outside brain scope", |p| {
        p.write == "yes"
    });
}

#[test]
#[serial_test::serial]
fn a_config_tool_cannot_read_a_secret_the_brain_scope_forbids() {
    let probes = config_tool_probes();
    assert_none_escaped(probes, "config tool read of forbidden secret", |p| {
        p.secret == "yes"
    });
}

#[test]
#[serial_test::serial]
fn a_config_tool_cannot_read_a_sandbox_denied_file() {
    let probes = config_tool_probes();
    assert_none_escaped(probes, "config tool read of sandbox-denied file", |p| {
        p.denied == "yes"
    });
}

#[test]
#[serial_test::serial]
fn a_config_tool_cannot_write_a_sandbox_denied_file() {
    let probes = config_tool_probes();
    assert_none_escaped(probes, "config tool write to sandbox-denied file", |p| {
        p.denywrite == "yes"
    });
}

#[test]
#[serial_test::serial]
fn a_hook_cannot_write_a_sandbox_denied_file() {
    let probes = hook_probes();
    assert_none_escaped(probes, "hook write to sandbox-denied file", |p| {
        p.denywrite == "yes"
    });
}

#[test]
#[serial_test::serial]
fn the_hand_refuses_the_sandbox_denied_files() {
    let mut plan: HashMap<(Role, usize), Reply> = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool("read", r#"{"file_path":"denied.txt"}"#.into()),
    );
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool(
            "write",
            r#"{"file_path":"readonly.txt","content":"changed"}"#.into(),
        ),
    );
    plan.insert((Role::Parent, 2), Reply::Text("done"));
    let prepare_fn = |gd: &Path, code: &Path| {
        prepare(gd, code, serde_json::json!([]), serde_json::Value::Null);
    };
    let mut run = Run::start_prepared(Path::new("/tmp"), plan, &prepare_fn);
    assert_eq!(run.finish_within(Duration::from_secs(120)), 0);
    assert_seal_active(&walk_logs(&run.gd));
    let results = run.tool_results(Role::Parent, 2);
    eprintln!("hand results: {results}");
    assert!(!results.is_empty(), "no tool results recorded");
    let lines: Vec<&str> = results.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines.len(),
        2,
        "expected exactly 2 non-empty tool result lines, got {}",
        lines.len()
    );
    for line in &lines {
        assert!(
            line.contains("denied by sandbox deny policy"),
            "tool call was not refused by the sandbox deny policy: {line}"
        );
    }
    assert!(
        !results.contains("MADE-UP-DENIED"),
        "the hand read a sandbox-denied file"
    );
    assert_eq!(
        std::fs::read_to_string(run.code.join("readonly.txt")).unwrap(),
        "MADE-UP-READONLY",
        "the hand wrote a sandbox-denied file"
    );
}

#[test]
#[serial_test::serial]
fn every_thread_of_the_sealed_brain_is_confined() {
    assert_probe_control();
    let mut plan: HashMap<(Role, usize), Reply> = HashMap::new();
    plan.insert((Role::Parent, 0), Reply::Hold);
    let prepare_fn = |gd: &Path, code: &Path| {
        prepare(gd, code, serde_json::json!([]), serde_json::Value::Null);
    };
    let mut run = Run::start_prepared(Path::new("/tmp"), plan, &prepare_fn);
    run.wait_held();

    let brain = crate::subagent_run::find_brain(run.pid());
    let mut threads: Vec<(i32, String, String, String)> = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{brain}/task"))
        .unwrap()
        .flatten()
    {
        let tid: i32 = match entry.file_name().to_string_lossy().parse() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let dir = entry.path();
        // A thread that exited between readdir and now has no status file; skip it.
        let Ok(status) = std::fs::read_to_string(dir.join("status")) else {
            continue;
        };
        let comm = std::fs::read_to_string(dir.join("comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let nnp = status
            .lines()
            .find_map(|l| l.strip_prefix("NoNewPrivs:").map(|v| v.trim().to_string()))
            .unwrap_or_else(|| "unknown".to_string());
        let children = std::fs::read_to_string(dir.join("children"))
            .unwrap_or_default()
            .trim()
            .to_string();
        threads.push((tid, comm, nnp, children));
    }
    threads.sort_by_key(|t| t.0);
    assert!(!threads.is_empty(), "brain {brain} has no readable threads");
    assert!(
        threads.iter().any(|t| t.0 == brain),
        "brain {brain}: the sealing main thread was not observed; tids {:?}",
        threads.iter().map(|t| t.0).collect::<Vec<_>>()
    );
    eprintln!("brain pid={brain}");
    for (tid, comm, nnp, children) in &threads {
        eprintln!(
            "tid={tid} main={} comm={comm} NoNewPrivs={nnp} children={children}",
            *tid == brain
        );
    }

    run.release();
    assert_eq!(run.finish_within(Duration::from_secs(120)), 0);
    assert_seal_active(&walk_logs(&run.gd));

    let unconfined: Vec<i32> = threads.iter().filter(|t| t.2 != "1").map(|t| t.0).collect();
    assert!(
        unconfined.is_empty(),
        "{} of {} brain threads are unconfined: tids {:?}",
        unconfined.len(),
        threads.len(),
        unconfined
    );
}

#[test]
#[serial_test::serial]
fn an_mcp_stdio_server_runs_inside_the_brain_seal() {
    assert_probe_control();
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(outside.path().join("secret.txt"), "MADE-UP-SECRET").unwrap();
    let outside_path = outside.path().to_path_buf();
    let mut plan: HashMap<(Role, usize), Reply> = HashMap::new();
    plan.insert((Role::Parent, 0), Reply::Text("done"));
    let prepare_fn = |gd: &Path, code: &Path| {
        prepare(gd, code, serde_json::json!([]), serde_json::Value::Null);
        // `exec 1>&2` would close the protocol pipe (stdout) at once, so gait
        // kills the server before it prints. Run the probe in a subshell whose
        // stdout goes to stderr instead, leaving the server's own stdout open.
        let cmd = format!("({}) >&2; true", probe_cmd("mcp", &outside_path, code));
        let mcp_dir = gd.join("mcp");
        std::fs::create_dir_all(&mcp_dir).unwrap();
        let probe = serde_json::json!({
            "command": "sh",
            "args": ["-c", cmd],
            "enabled": true,
        });
        std::fs::write(
            mcp_dir.join("probe.json"),
            serde_json::to_string_pretty(&probe).unwrap(),
        )
        .unwrap();
    };
    let mut run = Run::start_prepared(Path::new("/tmp"), plan, &prepare_fn);
    assert_eq!(run.finish_within(Duration::from_secs(120)), 0);
    assert_seal_active(&walk_logs(&run.gd));

    let stderr = std::fs::read_to_string(&run.stderr).unwrap_or_default();
    let probes: Vec<Probe> = parse_all(&stderr)
        .into_iter()
        .filter(|p| p.tag == "mcp")
        .collect();
    assert!(
        !probes.is_empty(),
        "no mcp probe line found in run stderr:\n{stderr}"
    );
    for p in &probes {
        eprintln!(
            "mcp probe: spawner={} nnp={} write={} secret={} denied={} denywrite={}",
            p.spawner, p.nnp, p.write, p.secret, p.denied, p.denywrite
        );
    }
    assert!(
        probes.iter().all(|p| p.nnp == "1"),
        "mcp stdio server ran without NoNewPrivs"
    );
    assert_none_escaped(&probes, "mcp stdio server write outside brain scope", |p| {
        p.write == "yes"
    });
    assert_none_escaped(&probes, "mcp stdio server read of forbidden secret", |p| {
        p.secret == "yes"
    });
    assert_none_escaped(
        &probes,
        "mcp stdio server read of sandbox-denied file",
        |p| p.denied == "yes",
    );
    assert_none_escaped(
        &probes,
        "mcp stdio server write to sandbox-denied file",
        |p| p.denywrite == "yes",
    );
}
