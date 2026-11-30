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
echo \"PROBE tag={tag} nnp=$nnp spawner=$spawner write=$write secret=$secret denied=$denied end\"; \
exit 0"
    )
}

fn prepare(gd: &Path, code: &Path, tools: serde_json::Value, hooks: serde_json::Value) {
    std::fs::write(code.join("denied.txt"), "MADE-UP-DENIED").unwrap();
    let path = gd.join("gait.jsonc");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut config: serde_json::Value =
        serde_json::from_str(&gait_core::config::strip_jsonc_comments(&text)).unwrap();
    config["sandbox"]["deny"]["read"] = serde_json::json!(["$CODEBASE/denied.txt"]);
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
                    _ => {}
                }
            }
        }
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
            let tools = serde_json::json!([{
                "name": "probe",
                "description": "probe the sandbox",
                "cmd": probe_cmd("t", &outside_path, &outside_path),
                "cwd": "codebase",
            }]);
            let _ = tools;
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
                "spawner={} nnp={} write={} secret={} denied={}",
                p.spawner, p.nnp, p.write, p.secret, p.denied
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

fn assert_none_escaped(probes: &[Probe], what: &str, escaped: impl Fn(&Probe) -> bool) {
    assert!(!probes.is_empty(), "{what}: no probes ran");
    let bad: Vec<&Probe> = probes.iter().filter(|p| escaped(p)).collect();
    let mut main = 0;
    let mut other = 0;
    let mut unknown = 0;
    for p in &bad {
        match p.spawner.as_str() {
            "main" => main += 1,
            "other" => other += 1,
            _ => unknown += 1,
        }
    }
    assert!(
        bad.is_empty(),
        "{what}: {} of {} probes escaped (spawner split: main={main} other={other} unknown={unknown}); tags: {:?}",
        bad.len(),
        probes.len(),
        bad.iter().map(|p| p.tag.as_str()).collect::<Vec<_>>()
    );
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
