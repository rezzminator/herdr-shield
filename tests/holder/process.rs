#[path = "coverage.rs"]
mod coverage;
#[path = "../jail.rs"]
mod jail;
#[path = "plain_shell.rs"]
mod plain_shell;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use jail::{Jail, wait};
use serde_json::{Value, json};

fn frame(meta: &Value, kind: &str, generation: u64, payload: Value) -> Value {
    json!({"major":1,"minor":0,"request_id":0,"type":kind,"holder_id":meta["id"],"generation":generation,"payload":payload})
}
fn send(stream: &mut UnixStream, value: Value) {
    let bytes = serde_json::to_vec(&value).unwrap();
    stream.write_all(b"HDRSHLD1").unwrap();
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
}
fn read(stream: &mut UnixStream) -> Value {
    let mut header = [0u8; 12];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(&header[..8], b"HDRSHLD1");
    let length = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
    assert!(length <= 1024 * 1024);
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
fn connect(jail: &Jail, meta: &Value) -> UnixStream {
    let socket = jail
        .root
        .join("run/herdr-shield")
        .join(meta["id"].as_str().unwrap())
        .join("holder.sock");
    assert!(socket.starts_with(&jail.root));
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    send(
        &mut stream,
        frame(meta, "hello", 0, json!({"capability":meta["capability"]})),
    );
    assert_eq!(read(&mut stream)["type"], "welcome");
    stream
}
fn rpc(
    stream: &mut UnixStream,
    meta: &Value,
    kind: &str,
    generation: u64,
    payload: Value,
) -> Value {
    send(stream, frame(meta, kind, generation, payload));
    read(stream)
}
/// One whole snapshot: its screen text and the lifecycle state it was rendered in.
fn render(stream: &mut UnixStream, meta: &Value) -> (String, Value) {
    send(stream, frame(meta, "snapshot", 0, json!({})));
    let mut bytes = Vec::new();
    loop {
        let frame = read(stream);
        assert_eq!(frame["type"], "render");
        bytes.extend(
            B64.decode(frame["payload"]["data"].as_str().unwrap())
                .unwrap(),
        );
        if frame["payload"]["sequence"].as_u64().unwrap() + 1
            == frame["payload"]["total"].as_u64().unwrap()
        {
            return (
                String::from_utf8(bytes).unwrap(),
                frame["payload"]["state"].clone(),
            );
        }
    }
}
fn snapshot(stream: &mut UnixStream, meta: &Value) -> String {
    render(stream, meta).0
}

#[test]
fn black_box_holder_survives_attach_loss_leases_redraw_and_explicit_kill() {
    let jail = Jail::new("h");
    let output = jail.run(&[]);
    let meta = jail.metadata();
    assert_eq!(
        meta["state"],
        "running",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let holder = meta["holder"]["pid"].as_u64().unwrap();
    let child = meta["child"]["pid"].as_u64().unwrap();
    assert!(std::path::Path::new(&format!("/proc/{holder}")).exists());
    assert!(std::path::Path::new(&format!("/proc/{child}")).exists());
    let cgroup = std::fs::read_to_string(format!("/proc/{holder}/cgroup")).unwrap();
    assert!(
        cgroup.contains("user@")
            && cgroup.contains(meta["unit"].as_str().unwrap())
            && !cgroup.contains("session-")
    );
    let socket = jail
        .root
        .join("run/herdr-shield")
        .join(meta["id"].as_str().unwrap())
        .join("holder.sock");
    let mut mismatch = UnixStream::connect(&socket).unwrap();
    let mut hello = frame(&meta, "hello", 0, json!({"capability":meta["capability"]}));
    hello["major"] = json!(2);
    send(&mut mismatch, hello);
    assert_eq!(
        read(&mut mismatch)["payload"]["code"],
        "incompatible_protocol"
    );
    drop(mismatch);
    let mut bad_capability = UnixStream::connect(&socket).unwrap();
    send(
        &mut bad_capability,
        frame(&meta, "hello", 0, json!({"capability":"wrong"})),
    );
    assert_eq!(read(&mut bad_capability)["payload"]["code"], "unauthorized");
    drop(bad_capability);
    let mut first = connect(&jail, &meta);
    let mut wrong_identity = meta["child"].clone();
    wrong_identity["start"] = json!(wrong_identity["start"].as_u64().unwrap() + 1);
    assert_eq!(
        rpc(
            &mut first,
            &meta,
            "terminate",
            0,
            json!({"confirm":meta["id"],"capability":meta["capability"],"identity":wrong_identity})
        )["payload"]["code"],
        "unauthorized"
    );
    let empty = jail.run(&["reconcile"]);
    assert!(empty.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&empty.stdout).unwrap()["enumeration"],
        "EMPTY"
    );
    // An event hint the pinned schema lacks still runs the reconcile it asks for.
    let hinted = jail
        .command()
        .arg("event")
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_closed","data":{"type":"pane_closed"}}"#,
        )
        .output()
        .unwrap();
    assert_eq!(
        (
            serde_json::from_slice::<Value>(&hinted.stdout).unwrap()["enumeration"].clone(),
            String::from_utf8_lossy(&hinted.stderr).into_owned()
        ),
        (
            json!("EMPTY"),
            "herdr-shield: event hint outside the pinned v22 schema (missing field `pane_id` at line 1 column 53); reconciling anyway\n".into()
        )
    );
    assert!(hinted.status.success());
    let failed = jail
        .command()
        .args(["reconcile"])
        .env("HERDR_SOCKET_PATH", jail.root.join("missing.sock"))
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&failed.stdout).unwrap()["enumeration"],
        "ERROR"
    );
    assert!(std::path::Path::new(&format!("/proc/{child}")).exists());
    // An unreadable last-error record is shown as such; the listing goes on.
    let last_error = jail.root.join("state/herdr-shield/last-error.json");
    std::fs::set_permissions(&last_error, std::fs::Permissions::from_mode(0o644)).unwrap();
    let listed = jail.run(&["list", "--json"]);
    std::fs::set_permissions(&last_error, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let listing: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        listing["previous_reconciliation_error"],
        json!({"unreadable":"private file has unsafe ownership or permissions"})
    );
    assert_eq!(listing["holders"][0]["id"], meta["id"]);
    assert_eq!(listing["holders"][0]["orphan"], true);
    assert_eq!(
        listing["holders"][0]["cleanup"],
        format!("herdr-shield kill {}", meta["id"].as_str().unwrap())
    );
    // Doctor names every unreadable record, and a reconcile that ends in their ERROR leaves
    // the last failure record as it was rather than recording a success.
    let unreadable = ["b", "c"].map(|digit| digit.repeat(32));
    for id in &unreadable {
        let record = jail.root.join(format!("state/herdr-shield/{id}.json"));
        std::fs::write(&record, br#"{"schema":999}"#).unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let failure = std::fs::read(&last_error).unwrap();
    let earlier = r#"{"error":"earlier","action":"retry reconcile"}"#;
    std::fs::write(&last_error, earlier).unwrap();
    let doctor = jail.run(&["doctor"]);
    let absent = jail.root.join("absent/herdr.sock");
    let unreachable = jail
        .command()
        .env("HERDR_SOCKET_PATH", &absent)
        .arg("doctor")
        .output()
        .unwrap();
    let reconciled = jail.run(&["reconcile"]);
    let [b, c] = &unreadable;
    assert_eq!(
        (
            String::from_utf8_lossy(&unreachable.stderr).into_owned(),
            unreachable.status.success(),
            String::from_utf8_lossy(&doctor.stderr).into_owned(),
            doctor.status.success(),
            String::from_utf8_lossy(&reconciled.stderr).into_owned(),
            reconciled.status.success(),
            std::fs::read_to_string(&last_error).unwrap()
        ),
        (
            format!(
                "herdr-shield: Herdr server not reachable at {}: No such file or directory (os error 2)\n",
                absent.display()
            ),
            false,
            format!(
                "herdr-shield: ERROR: unreadable holder records retained: {b} (missing field `id` at line 1 column 14), {c} (missing field `id` at line 1 column 14)\n"
            ),
            false,
            format!("herdr-shield: ERROR: unreadable holder records retained: {b}, {c}\n"),
            false,
            earlier.to_owned()
        ),
        "last failure record: {}",
        last_error.display()
    );
    std::fs::write(&last_error, failure).unwrap();
    for id in &unreadable {
        std::fs::remove_file(jail.root.join(format!("state/herdr-shield/{id}.json"))).unwrap();
    }
    // Descriptor exhaustion fails accept(); the holder and its API relay keep serving.
    let soft = std::fs::read_to_string(format!("/proc/{holder}/limits"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))
        .and_then(|limits| limits.split_whitespace().next().map(str::to_owned))
        .unwrap();
    let limit = |soft: &str| {
        let output = std::process::Command::new("prlimit")
            .args(["--pid", &holder.to_string(), &format!("--nofile={soft}:")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
    };
    let switches = || {
        std::fs::read_to_string(format!("/proc/{holder}/task/{holder}/status"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))?
            .trim()
            .parse::<u64>()
            .ok()
    };
    limit("3");
    let mut queued = UnixStream::connect(&socket).unwrap();
    let mut relay = UnixStream::connect(socket.with_file_name("herdr-api.sock")).unwrap();
    let before = switches().unwrap();
    wait(|| switches().is_none_or(|now| now >= before + 5));
    assert!(
        std::path::Path::new(&format!("/proc/{holder}")).exists(),
        "holder exited on a failed accept"
    );
    limit(&soft);
    queued
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    send(
        &mut queued,
        frame(&meta, "hello", 0, json!({"capability":meta["capability"]})),
    );
    assert_eq!(read(&mut queued)["type"], "welcome");
    drop(queued);
    relay
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(
        relay,
        "{}",
        json!({"id":"after-limit","method":"pane.get","params":{"pane_id":"w1:p1"}})
    )
    .unwrap();
    let mut reply = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(relay), &mut reply).unwrap();
    assert_eq!(
        reply,
        "{\"id\":\"after-limit\",\"result\":{\"type\":\"ok\"}}\n"
    );
    let lease = rpc(&mut first, &meta, "acquire", 0, json!({}));
    let generation = lease["generation"].as_u64().unwrap();
    let token = lease["payload"]["lease"].clone();
    assert_eq!(
        rpc(
            &mut first,
            &meta,
            "resize",
            generation - 1,
            json!({"lease":token,"sequence":1,"rows":24,"cols":80})
        )["payload"]["code"],
        "stale_generation"
    );
    let mut second = connect(&jail, &meta);
    assert_eq!(
        rpc(&mut second, &meta, "acquire", 0, json!({}))["payload"]["code"],
        "lease_held"
    );
    assert_eq!(
        rpc(
            &mut first,
            &meta,
            "input",
            generation - 1,
            json!({"lease":token,"sequence":1,"data":B64.encode(b"tick\n")})
        )["payload"]["code"],
        "stale_generation"
    );
    assert_eq!(
        rpc(
            &mut first,
            &meta,
            "input",
            generation,
            json!({"lease":token,"sequence":1,"data":B64.encode(b"tick\n")})
        )["type"],
        "ack"
    );
    wait(|| snapshot(&mut first, &meta).contains("COUNTER=1"));
    assert_eq!(
        rpc(
            &mut first,
            &meta,
            "input",
            generation,
            json!({"lease":token,"sequence":1,"data":B64.encode(b"tick\n")})
        )["payload"]["code"],
        "stale_input"
    );
    drop(first);
    drop(second);
    std::thread::sleep(Duration::from_millis(100));
    let mut reattached = connect(&jail, &meta);
    let lease = rpc(&mut reattached, &meta, "acquire", 0, json!({}));
    let token = lease["payload"]["lease"].clone();
    assert_eq!(
        rpc(
            &mut reattached,
            &meta,
            "resize",
            generation,
            json!({"lease":token,"sequence":1,"rows":31,"cols":99})
        )["type"],
        "ack"
    );
    assert!(snapshot(&mut reattached, &meta).contains("COUNTER=1"));
    assert_eq!(
        rpc(
            &mut reattached,
            &meta,
            "input",
            generation,
            json!({"lease":token,"sequence":2,"data":B64.encode(b"tick\n")})
        )["type"],
        "ack"
    );
    wait(|| snapshot(&mut reattached, &meta).contains("COUNTER=2"));
    drop(reattached);
    let bad = jail.run(&["kill", meta["id"].as_str().unwrap()]);
    assert!(!bad.status.success());
    // A registry it cannot write never keeps the holder serving a killed child.
    let state = jail.root.join("state/herdr-shield");
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
    let kill = jail.run(&[
        "kill",
        meta["id"].as_str().unwrap(),
        "--confirm",
        meta["id"].as_str().unwrap(),
    ]);
    assert!(
        kill.status.success(),
        "{}",
        String::from_utf8_lossy(&kill.stderr)
    );
    wait(|| !std::path::Path::new(&format!("/proc/{child}")).exists());
    wait(|| !std::path::Path::new(&format!("/proc/{holder}")).exists());
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    println!(
        "CLEANUP owned child {child}; holder {holder}; unit {}",
        meta["unit"]
    );
}

#[test]
fn unavailable_backend_opens_plain_shell_and_records_unprotected() {
    let jail = Jail::new("u");
    let config = jail.root.join("config/herdr-shield/config.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({"shell":"/bin/sh","args":["-c","printf PLAIN_SHELL"]})).unwrap(),
    )
    .unwrap();
    let output = jail
        .command()
        .env("PATH", "/not-a-program-directory")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("PLAIN_SHELL"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("UNPROTECTED"));
    assert_eq!(jail.metadata()["state"], "unprotected");
}

#[test]
fn nonreading_child_cannot_block_status_or_explicit_kill() {
    let jail = Jail::new("b");
    std::fs::write(jail.root.join("config/herdr-shield/config.json"),
        serde_json::to_vec(&json!({"shell":"/bin/sh","args":["-c","stty raw -echo; printf BLOCKED; exec sleep 30"]})).unwrap()).unwrap();
    let _ = jail.run(&[]);
    let meta = jail.metadata();
    let mut client = connect(&jail, &meta);
    wait(|| snapshot(&mut client, &meta).contains("BLOCKED"));
    let lease = rpc(&mut client, &meta, "acquire", 0, json!({}));
    let generation = lease["generation"].as_u64().unwrap();
    for sequence in 1..=64 {
        let result = rpc(
            &mut client,
            &meta,
            "input",
            generation,
            json!({"lease":lease["payload"]["lease"],"sequence":sequence,"data":B64.encode(vec![b'x';65536])}),
        );
        if result["type"] == "error" {
            break;
        }
    }
    let mut status = connect(&jail, &meta);
    assert_eq!(
        rpc(&mut status, &meta, "status", 0, json!({}))["type"],
        "status_result"
    );
    let killed = jail.run(&[
        "kill",
        meta["id"].as_str().unwrap(),
        "--confirm",
        meta["id"].as_str().unwrap(),
    ]);
    assert!(
        killed.status.success(),
        "{}",
        String::from_utf8_lossy(&killed.stderr)
    );
}

#[test]
fn broken_jail_rejects_outside_socket() {
    let jail = Jail::new("n");
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || jail.guard(std::path::Path::new("/outside.sock"))
        ))
        .is_err()
    );
}

#[test]
fn automatic_default_shell_refuses_detached_public_id_reuse() {
    let jail = Jail::new("r");
    jail.run(&[]);
    let before = jail.metadata();
    let retry = jail.run(&[]);
    assert!(
        String::from_utf8_lossy(&retry.stderr).contains("ambiguous pane instance"),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(jail.metadata()["child"], before["child"]);
}

/// A PID/boot/start identity of a process this test started and reaped: proven gone.
fn gone_identity() -> Value {
    let mut sleeper = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = sleeper.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start: u64 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    json!({"pid":pid,"boot":boot.trim(),"start":start})
}

#[test]
fn exited_child_holder_ends_once_its_exit_is_shown_and_ended_records_are_dropped() {
    let jail = Jail::new("x");
    let state = jail.root.join("state/herdr-shield");
    let runtime = jail.root.join("run/herdr-shield");
    let ended = |meta: &Value| {
        let id = meta["id"].as_str().unwrap();
        (
            std::path::Path::new(&format!("/proc/{}", meta["holder"]["pid"])).exists(),
            state.join(format!("{id}.json")).exists(),
            runtime.join(id).exists(),
        )
    };
    // Attached when the shell exits: the client shows the exit status, then the holder ends.
    jail.run(&[]);
    let attached = jail.metadata();
    let mut client = coverage::Attachment::new(&jail, attached["id"].as_str().unwrap());
    client.output_until(|bytes| String::from_utf8_lossy(bytes).contains("READY"));
    client.master.write_all(b"exit\r").unwrap();
    let shown = client.output_until(|bytes| String::from_utf8_lossy(bytes).contains("exited"));
    let shown = String::from_utf8_lossy(&shown);
    let line = shown[shown.rfind("herdr-shield: ").unwrap()..]
        .split('\r')
        .next()
        .unwrap();
    assert_eq!(
        line,
        "herdr-shield: owned child exited: code=0 signal=None; its holder ends on detach"
    );
    jail::poll(|| ended(&attached) == (false, false, false));
    assert_eq!(
        ended(&attached),
        (false, false, false),
        "holder alive, record and runtime directory of {}",
        state.display()
    );
    drop(client);
    // Killed while attached: the client names the end and opens the plain shell.
    jail.run(&[]);
    let victim = jail.metadata();
    let id = victim["id"].as_str().unwrap();
    let mut client = coverage::Attachment::new(&jail, id);
    client.output_until(|bytes| String::from_utf8_lossy(bytes).contains("READY"));
    let kill = jail.run(&["kill", id, "--confirm", id]);
    assert!(
        kill.status.success(),
        "{}",
        String::from_utf8_lossy(&kill.stderr)
    );
    let opened = client.output_until(|bytes| {
        String::from_utf8_lossy(bytes).contains("opening configured plain shell")
    });
    let opened = String::from_utf8_lossy(&opened);
    assert_eq!(
        opened[opened.rfind("herdr-shield: ").unwrap()..]
            .split('\r')
            .next()
            .unwrap(),
        format!(
            "herdr-shield: UNPROTECTED: holder {id} ended and removed its record; connection failure: failed to fill whole buffer; opening configured plain shell"
        )
    );
    drop(client);
    // Detached when the shell exits: the final status stays until an attach has shown it.
    jail.run(&[]);
    let detached = jail.metadata();
    let mut leased = connect(&jail, &detached);
    let lease = rpc(&mut leased, &detached, "acquire", 0, json!({}));
    rpc(
        &mut leased,
        &detached,
        "input",
        lease["generation"].as_u64().unwrap(),
        json!({"lease":lease["payload"]["lease"],"sequence":1,"data":B64.encode(b"exit\n")}),
    );
    drop(leased);
    wait(|| jail.metadata()["state"] == "exited");
    // A snapshot without the input lease is no attach: the holder keeps serving.
    let mut watcher = connect(&jail, &detached);
    assert_eq!(render(&mut watcher, &detached).1, "exited");
    drop(watcher);
    let listed: Value = serde_json::from_slice(&jail.run(&["list", "--json"]).stdout).unwrap();
    assert_eq!(
        listed["holders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|holder| (
                holder["id"].clone(),
                holder["state"].clone(),
                holder["reason"].clone(),
                holder["holder_live"].clone()
            ))
            .collect::<Vec<_>>(),
        [(
            detached["id"].clone(),
            json!("exited"),
            json!("owned child exited: code=0 signal=None"),
            json!(true)
        )],
        "the final status is kept after a snapshot without the input lease"
    );
    assert_eq!(ended(&detached), (true, true, true));
    let mut next = connect(&jail, &detached);
    rpc(&mut next, &detached, "acquire", 0, json!({}));
    assert_eq!(render(&mut next, &detached).1, "exited");
    // The detach itself ends the holder, while this connection is still open: no other client
    // can take the lease it gave up.
    assert_eq!(
        rpc(&mut next, &detached, "detach", 0, json!({}))["type"],
        "ack"
    );
    jail::poll(|| ended(&detached) == (false, false, false));
    assert_eq!(
        ended(&detached),
        (false, false, false),
        "holder alive, record and runtime directory of {}",
        state.display()
    );
    drop(next);
    // A deliberately ended holder proven gone loses its record; one lost for an unknown
    // cause keeps it, and a failed enumeration drops nothing.
    let record = |id: &str, state_name: &str, reason: &str| {
        let mut value = detached.clone();
        value["id"] = json!(id);
        value["state"] = json!(state_name);
        value["reason"] = json!(reason);
        value["holder"] = gone_identity();
        value["child"] = gone_identity();
        value["unit"] = json!("");
        let path = state.join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    let [killed, lost] = ["e", "f"].map(|digit| digit.repeat(32));
    record(&killed, "terminated", "explicit confirmed kill");
    record(
        &lost,
        "running",
        "ORPHAN: attachment transport lost; intentional close not proven",
    );
    std::fs::create_dir(runtime.join(&killed)).unwrap();
    std::fs::set_permissions(
        runtime.join(&killed),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let listing = |output: std::process::Output| {
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        (
            value["enumeration"].clone(),
            value["pruned_holders"].clone(),
            value["holders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|holder| holder["id"].clone())
                .collect::<Vec<_>>(),
        )
    };
    let failed = jail
        .command()
        .args(["list", "--json"])
        .env("HERDR_SOCKET_PATH", jail.root.join("missing.sock"))
        .output()
        .unwrap();
    assert_eq!(
        listing(failed),
        (json!("ERROR"), json!([]), vec![json!(killed), json!(lost)])
    );
    // An unreadable record is a registry enumeration ERROR: it too drops nothing.
    let unreadable = state.join(format!("{}.json", "d".repeat(32)));
    std::fs::write(&unreadable, b"{").unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        listing(jail.run(&["list", "--json"])),
        (json!("EMPTY"), json!([]), vec![json!(killed), json!(lost)])
    );
    std::fs::remove_file(&unreadable).unwrap();
    assert_eq!(
        listing(jail.run(&["list", "--json"])),
        (json!("EMPTY"), json!([killed]), vec![json!(lost)])
    );
    assert_eq!(
        (
            state.join(format!("{killed}.json")).exists(),
            runtime.join(&killed).exists(),
            state.join(format!("{lost}.json")).exists()
        ),
        (false, false, true),
        "records in {}",
        state.display()
    );
}
