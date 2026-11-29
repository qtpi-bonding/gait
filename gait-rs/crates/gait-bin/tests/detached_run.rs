#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serial_test::serial;

use super::subagent_run::{
    alive, cgroup_mode, context, find_brain, shell, spawn, wait_dead, wait_file, walk_logs, Reply,
    Role, Run,
};

const NOT_PARENT: &[&str] = &["PARENT-PROMPT"];
const NOT_DEEP: &[&str] = &["PARENT-PROMPT", "CHILD-TASK"];

fn spawn_detached(task: &str) -> Reply {
    Reply::Tool(
        "spawn_agent",
        serde_json::json!({"task": task, "inference": "fake", "detached": true}).to_string(),
    )
}

fn hold(name: &str) -> Reply {
    shell(&format!(
        "echo $PPID > {name}.hand.tmp && mv {name}.hand.tmp {name}.hand; n=0; while [ ! -e {name}.go ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done; test -e {name}.go && echo {name}-released"
    ))
}

struct Agent {
    spine: i32,
    hand: i32,
}

fn wait_agent(run: &Run, name: &str) -> Agent {
    let hand = wait_file(&run.code, &format!("{name}.hand"));
    let stat = fs::read_to_string(format!("/proc/{hand}/stat")).unwrap();
    let close = stat.rfind(')').unwrap();
    let fields: Vec<_> = stat[close + 1..].split_whitespace().collect();
    let spine = fields[1].parse().unwrap();
    let cmdline = fs::read(format!("/proc/{spine}/cmdline")).unwrap();
    assert!(
        cmdline.split(|byte| *byte == 0).any(|arg| arg == b"run"),
        "spine {spine} has no run argument"
    );
    run.record(&[hand, spine]);
    Agent { spine, hand }
}

fn release(run: &Run, name: &str) {
    fs::write(run.code.join(format!("{name}.go")), "").unwrap();
}

fn mode(pid: i32) -> bool {
    let cgroup = cgroup_mode(pid);
    eprintln!(
        "containment mode: {}",
        if cgroup { "cgroup" } else { "process-group" }
    );
    cgroup
}

fn log_of(run: &Run, task: &str, not: &[&str]) -> Option<String> {
    walk_logs(&run.gd)
        .into_iter()
        .find(|log| log.contains(task) && not.iter().all(|text| !log.contains(text)))
}

fn wait_log(run: &Run, task: &str, not: &[&str], needles: &[&str]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(log) = log_of(run, task, not) {
            if needles.iter().all(|needle| log.contains(needle)) {
                return;
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "log did not contain {:?}: {}; {}",
                needles,
                log_of(run, task, not).unwrap_or_else(|| "no log".to_string()),
                context(run)
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn finishes(run: &Run, agent: &Agent, task: &str, not: &[&str], text: &str) {
    assert!(alive(agent.spine));
    assert!(alive(agent.hand));
    release(run, task.to_ascii_lowercase().trim_end_matches("-task"));
    wait_log(run, task, not, &["turnResult", text]);
    assert!(wait_dead(agent.spine, 15));
}

fn parent_hold() -> Reply {
    Reply::Hold
}

#[test]
#[serial]
fn a_detached_agent_runs_to_its_own_end() {
    let mut plan = HashMap::new();
    plan.insert((Role::Parent, 0), spawn_detached("CHILD-TASK"));
    plan.insert((Role::Parent, 1), parent_hold());
    plan.insert((Role::Child, 0), Reply::Text("child-done"));
    let mut run = Run::start(plan);
    run.wait_held();
    mode(find_brain(run.pid()));
    wait_log(
        &run,
        "CHILD-TASK",
        NOT_PARENT,
        &["turnResult", "child-done"],
    );
    assert!(alive(run.pid()));
    run.release();
    assert_eq!(run.finish(), 0);
}

fn detached_child_plan(child: Reply) -> HashMap<(Role, usize), Reply> {
    let mut plan = HashMap::new();
    plan.insert((Role::Parent, 0), spawn_detached("CHILD-TASK"));
    plan.insert((Role::Parent, 1), parent_hold());
    plan.insert((Role::Child, 0), child);
    plan.insert((Role::Child, 1), Reply::Text("child-done"));
    plan
}

#[test]
#[serial]
fn a_detached_agent_outlives_its_parents_exit() {
    let mut run = Run::start(detached_child_plan(hold("child")));
    run.wait_held();
    let agent = wait_agent(&run, "child");
    mode(find_brain(run.pid()));
    run.release();
    assert_eq!(run.finish(), 0);
    thread::sleep(Duration::from_secs(1));
    finishes(&run, &agent, "CHILD-TASK", NOT_PARENT, "child-done");
}

fn stopped_parent(signal: i32) {
    let mut run = Run::start(detached_child_plan(hold("child")));
    run.wait_held();
    let agent = wait_agent(&run, "child");
    mode(find_brain(run.pid()));
    unsafe { libc::kill(run.pid(), signal) };
    run.finish();
    thread::sleep(Duration::from_secs(1));
    finishes(&run, &agent, "CHILD-TASK", NOT_PARENT, "child-done");
}

#[test]
#[serial]
fn a_detached_agent_outlives_its_parents_stop() {
    stopped_parent(libc::SIGINT);
}

#[test]
#[serial]
fn a_detached_agent_outlives_its_sigkilled_parent() {
    stopped_parent(libc::SIGKILL);
}

#[test]
#[serial]
fn a_stop_to_one_detached_peer_spares_its_sibling() {
    let mut plan = HashMap::new();
    plan.insert((Role::Parent, 0), spawn_detached("CHILD-TASK"));
    plan.insert((Role::Parent, 1), spawn_detached("PEER-TASK"));
    plan.insert((Role::Parent, 2), parent_hold());
    plan.insert((Role::Child, 0), hold("child"));
    plan.insert((Role::Peer, 0), hold("peer"));
    plan.insert((Role::Peer, 1), Reply::Text("peer-done"));
    let mut run = Run::start(plan);
    run.wait_held();
    let child = wait_agent(&run, "child");
    let peer = wait_agent(&run, "peer");
    mode(find_brain(run.pid()));
    unsafe { libc::kill(child.spine, libc::SIGINT) };
    assert!(wait_dead(child.spine, 15));
    wait_log(
        &run,
        "CHILD-TASK",
        NOT_PARENT,
        &["turnResult", "runCancelled"],
    );
    thread::sleep(Duration::from_secs(1));
    assert!(alive(run.pid()));
    finishes(&run, &peer, "PEER-TASK", NOT_PARENT, "peer-done");
    run.release();
    assert_eq!(run.finish(), 0);
}

fn nested_plan(detached: bool, child_first_hold: bool) -> HashMap<(Role, usize), Reply> {
    let mut p = HashMap::new();
    p.insert(
        (Role::Parent, 0),
        if detached {
            spawn_detached("CHILD-TASK")
        } else {
            spawn("CHILD-TASK")
        },
    );
    p.insert((Role::Parent, 1), parent_hold());
    if child_first_hold {
        p.insert((Role::Child, 0), hold("child"));
        p.insert((Role::Child, 1), spawn_detached("DEEP-TASK"));
        p.insert((Role::Child, 2), Reply::Text("child-done"));
    } else {
        p.insert((Role::Child, 0), spawn_detached("DEEP-TASK"));
        p.insert((Role::Child, 1), Reply::Text("child-done"));
    }
    p.insert((Role::Deep, 0), hold("deep"));
    p.insert((Role::Deep, 1), Reply::Text("deep-done"));
    p
}

#[test]
#[serial]
fn a_detached_agent_of_a_blocking_subagent_outlives_it_and_the_parent() {
    let mut run = Run::start(nested_plan(false, false));
    run.wait_held();
    let deep = wait_agent(&run, "deep");
    mode(find_brain(run.pid()));
    thread::sleep(Duration::from_secs(1));
    assert!(alive(deep.spine));
    unsafe { libc::kill(run.pid(), libc::SIGINT) };
    run.finish();
    thread::sleep(Duration::from_secs(1));
    finishes(&run, &deep, "DEEP-TASK", NOT_DEEP, "deep-done");
}

#[test]
#[serial]
fn a_detached_agent_of_a_detached_agent_outlives_it() {
    let mut run = Run::start(nested_plan(true, true));
    run.wait_held();
    let child = wait_agent(&run, "child");
    mode(find_brain(run.pid()));
    release(&run, "child");
    let deep = wait_agent(&run, "deep");
    wait_log(
        &run,
        "CHILD-TASK",
        NOT_PARENT,
        &["turnResult", "child-done"],
    );
    assert!(wait_dead(child.spine, 15));
    thread::sleep(Duration::from_secs(1));
    assert!(alive(deep.spine));
    finishes(&run, &deep, "DEEP-TASK", NOT_DEEP, "deep-done");
    run.release();
    assert_eq!(run.finish(), 0);
}

fn stopped_nested_plan() -> HashMap<(Role, usize), Reply> {
    let mut p = HashMap::new();
    p.insert((Role::Parent, 0), spawn_detached("CHILD-TASK"));
    p.insert((Role::Parent, 1), parent_hold());
    p.insert((Role::Child, 0), spawn_detached("DEEP-TASK"));
    p.insert((Role::Child, 1), hold("child"));
    p.insert((Role::Child, 2), Reply::Text("child-done"));
    p.insert((Role::Deep, 0), hold("deep"));
    p.insert((Role::Deep, 1), Reply::Text("deep-done"));
    p
}

fn stopped_detached_ancestor(signal: i32) {
    let mut run = Run::start(stopped_nested_plan());
    run.wait_held();
    let child = wait_agent(&run, "child");
    let deep = wait_agent(&run, "deep");
    mode(find_brain(run.pid()));
    assert!(alive(child.spine));
    assert!(alive(deep.spine));
    unsafe { libc::kill(child.spine, signal) };
    assert!(wait_dead(child.spine, 15));
    if signal == libc::SIGINT {
        wait_log(
            &run,
            "CHILD-TASK",
            NOT_PARENT,
            &["turnResult", "runCancelled"],
        );
    }
    thread::sleep(Duration::from_secs(1));
    assert!(alive(run.pid()));
    finishes(&run, &deep, "DEEP-TASK", NOT_DEEP, "deep-done");
    release(&run, "child");
    run.release();
    assert_eq!(run.finish(), 0);
}

#[test]
#[serial]
fn a_detached_agent_of_a_detached_agent_outlives_its_stop() {
    stopped_detached_ancestor(libc::SIGINT);
}

#[test]
#[serial]
fn a_detached_agent_of_a_detached_agent_outlives_its_sigkill() {
    stopped_detached_ancestor(libc::SIGKILL);
}

#[test]
#[serial]
fn allow_intree_reaches_children_only_when_the_parent_has_it() {
    for flag in [true, false] {
        let mut p = HashMap::new();
        p.insert((Role::Parent, 0), spawn_detached("CHILD-TASK"));
        p.insert((Role::Parent, 1), spawn("PEER-TASK"));
        p.insert((Role::Parent, 2), Reply::Text("parent-done"));
        p.insert((Role::Child, 0), hold("child"));
        p.insert((Role::Child, 1), Reply::Text("child-done"));
        p.insert((Role::Peer, 0), hold("peer"));
        p.insert((Role::Peer, 1), Reply::Text("peer-done"));
        let args = if flag {
            &["--allow-intree"][..]
        } else {
            &[][..]
        };
        let mut run = Run::start_args(p, args);
        let child = wait_agent(&run, "child");
        let peer = wait_agent(&run, "peer");
        mode(find_brain(run.pid()));
        for spine in [child.spine, peer.spine] {
            let bytes = fs::read(format!("/proc/{spine}/cmdline")).unwrap();
            let has = bytes
                .split(|byte| *byte == 0)
                .any(|arg| arg == b"--allow-intree");
            assert_eq!(has, flag, "cmdline for {spine}: {bytes:?}");
        }
        release(&run, "child");
        release(&run, "peer");
        assert_eq!(run.finish(), 0);
        wait_log(
            &run,
            "CHILD-TASK",
            NOT_PARENT,
            &["turnResult", "child-done"],
        );
    }
}

#[test]
#[serial]
fn a_finished_detached_agent_resumes_its_parent() {
    let mut p = HashMap::new();
    p.insert((Role::Parent, 0), spawn_detached("CHILD-TASK"));
    p.insert((Role::Parent, 1), parent_hold());
    p.insert((Role::Child, 0), hold("child"));
    p.insert((Role::Child, 1), Reply::Text("child-done"));
    let mut run = Run::start(p);
    wait_agent(&run, "child");
    run.wait_held();
    mode(find_brain(run.pid()));
    run.release();
    assert_eq!(run.finish(), 0);
    release(&run, "child");
    wait_log(
        &run,
        "CHILD-TASK",
        NOT_PARENT,
        &["turnResult", "child-done"],
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if run
            .model
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.role == Role::Parent && request.body.contains("child-done"))
        {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("parent was not resumed; {}", context(&run));
}

fn gait_dirs(
    base: &Path,
    spines: &[i32],
    dirs_before: &std::collections::HashSet<std::ffi::OsString>,
) -> Vec<PathBuf> {
    fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !dirs_before.contains(&entry.file_name())
                && spines
                    .iter()
                    .any(|pid| name.starts_with(&format!("gait-{pid}-")))
            {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect()
}

fn cgroup_base(_run: &Run, brain: i32) -> PathBuf {
    let cgroup = fs::read_to_string(format!("/proc/{brain}/cgroup")).unwrap();
    let line = cgroup.lines().find(|line| line.starts_with("0::")).unwrap();
    PathBuf::from("/sys/fs/cgroup")
        .join(line.trim_start_matches("0::"))
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
#[serial]
fn no_empty_cgroup_directory_is_left_after_a_normal_run() {
    // Keep the three cases deliberately independent: each has its own cgroup ancestry.
    for case in 0..3 {
        let mut p = HashMap::new();
        let deep_case = match case {
            0 => {
                p.insert((Role::Parent, 0), spawn("CHILD-TASK"));
                p.insert((Role::Parent, 1), parent_hold());
                p.insert((Role::Child, 0), hold("child"));
                p.insert((Role::Child, 1), Reply::Text("child-done"));
                false
            }
            1 => {
                p.insert((Role::Parent, 0), spawn_detached("CHILD-TASK"));
                p.insert((Role::Parent, 1), parent_hold());
                p.insert((Role::Child, 0), hold("child"));
                p.insert((Role::Child, 1), Reply::Text("child-done"));
                false
            }
            _ => {
                p.insert((Role::Parent, 0), spawn("CHILD-TASK"));
                p.insert((Role::Parent, 1), parent_hold());
                p.insert((Role::Child, 0), hold("child"));
                p.insert((Role::Child, 1), spawn_detached("DEEP-TASK"));
                p.insert((Role::Child, 2), Reply::Text("child-done"));
                p.insert((Role::Deep, 0), hold("deep"));
                p.insert((Role::Deep, 1), Reply::Text("deep-done"));
                true
            }
        };
        let mut run = Run::start(p);
        let child = wait_agent(&run, "child");
        let parent_brain = find_brain(run.pid());
        let is_cgroup = mode(parent_brain);
        let base = cgroup_base(&run, parent_brain);
        let dirs_before = run.dirs_before.clone();
        let mut spines = vec![run.pid(), child.spine];
        if deep_case {
            release(&run, "child");
            let deep = wait_agent(&run, "deep");
            spines.push(deep.spine);
            run.wait_held();
            assert!(alive(deep.spine));
            release(&run, "deep");
            assert!(wait_dead(deep.spine, 15));
        } else {
            release(&run, "child");
            wait_log(
                &run,
                "CHILD-TASK",
                NOT_PARENT,
                &["turnResult", "child-done"],
            );
            assert!(wait_dead(child.spine, 15));
            run.wait_held();
        }
        run.release();
        assert_eq!(run.finish(), 0);
        if is_cgroup {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && !gait_dirs(&base, &spines, &dirs_before).is_empty() {
                thread::sleep(Duration::from_millis(100));
            }
        }
        let left = gait_dirs(&base, &spines, &dirs_before);
        assert!(left.is_empty(), "leftover cgroups: {left:?}");
    }
}
