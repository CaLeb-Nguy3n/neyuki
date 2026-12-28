//! End-to-end sandbox permission and execution-limit hardening tests.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::Duration;

use neyuki::compiler::{Options, compile_program};
use neyuki::vm::{ExecutionLimits, PermissionScope, Permissions, VM};

fn run_with(src: &str, perms: Permissions, limits: ExecutionLimits) -> Result<String, String> {
    let proto = compile_program(src, "sandbox_hardening.nyk", Options::RUN)?;
    let mut vm = VM::new();
    vm.set_permissions(perms);
    vm.set_limits(limits);
    vm.execute(proto).map(|v| v.to_string())
}

fn read_http_request_head(stream: &mut std::net::TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 256];
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    while !buf.ends_with(b"\r\n\r\n") && buf.len() < 4096 {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

#[test]
fn websocket_blocks_ssrf_fragment_userinfo_and_crlf() {
    let scope = PermissionScope::AllowList(vec!["allowed.com".into()]);
    let perms = Permissions::deny_all().with_net(scope);

    for script in [
        r#"local net = require("@neyuki/net"); net.websocket("wss://allowed.com#@169.254.169.254:80/")"#,
        r#"local net = require("@neyuki/net"); net.websocket("ws://allowed.com@169.254.169.254:80/")"#,
        r#"local net = require("@neyuki/net"); net.websocket("ws://allowed.com/chat\r\nX-Injected: 1")"#,
        r#"local net = require("@neyuki/net"); net.websocket("ws://allowed.com/chat\0null")"#,
        r#"local net = require("@neyuki/net"); net.websocket("ws://allowed.com/chat", { headers = { ["X-Bad"] = "v\r\nEvil: 1" } })"#,
    ] {
        let err = run_with(script, perms.clone(), ExecutionLimits::new()).unwrap_err();
        assert!(
            !err.contains("VM runtime panic caught"),
            "unexpected panic for {script}: {err}"
        );
    }
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> Option<std::net::TcpStream> {
    listener.set_nonblocking(true).ok()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                return Some(stream);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

#[test]
fn http_redirect_to_disallowed_host_is_blocked_without_connecting() {
    let disallowed = TcpListener::bind("127.0.0.1:0").unwrap();
    let disallowed_port = disallowed.local_addr().unwrap().port();
    disallowed.set_nonblocking(true).unwrap();

    let allowed = TcpListener::bind("127.0.0.1:0").unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let Some(mut stream) = accept_with_timeout(&allowed, Duration::from_secs(5)) else {
            return;
        };
        read_http_request_head(&mut stream);
        let reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{disallowed_port}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(reply.as_bytes());
    });

    let scope = PermissionScope::AllowList(vec![format!("127.0.0.1:{allowed_port}")]);
    let perms = Permissions::deny_all().with_net(scope);
    let src = format!(
        r#"local http = require("@neyuki/http"); return http.get("http://127.0.0.1:{allowed_port}/start")"#
    );
    let err = run_with(&src, perms, ExecutionLimits::new()).unwrap_err();
    server.join().unwrap();
    assert!(err.contains("permission denied"), "got: {err}");
    assert!(
        matches!(disallowed.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock),
        "disallowed redirect target must never receive a connection"
    );
}

#[test]
fn http_same_origin_redirect_still_succeeds_when_allowed() {
    let allowed = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = allowed.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let Some(mut first) = accept_with_timeout(&allowed, Duration::from_secs(5)) else {
            return;
        };
        read_http_request_head(&mut first);
        let _ = first.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let Some(mut second) = accept_with_timeout(&allowed, Duration::from_secs(5)) else {
            return;
        };
        read_http_request_head(&mut second);
        let _ = second
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    });

    let scope = PermissionScope::AllowList(vec![format!("127.0.0.1:{port}")]);
    let perms = Permissions::deny_all().with_net(scope);
    let src = format!(
        r#"local http = require("@neyuki/http"); local r = http.get("http://127.0.0.1:{port}/start"); return r.body"#
    );
    let out = run_with(&src, perms, ExecutionLimits::new()).unwrap();
    server.join().unwrap();
    assert_eq!(out, "ok");
}

#[test]
fn udp_disallowed_send_connect_and_multicast_are_rejected() {
    let scope = PermissionScope::AllowList(vec!["127.0.0.1:0".into()]);
    let perms = Permissions::deny_all().with_net(scope);

    let src = r#"
        local net = require("@neyuki/net")
        local sock = net.udp({ host = "127.0.0.1", port = 0 })
        local ok1, e1 = pcall(function() sock:sendTo("hi", "127.0.0.1", 9999) end)
        local ok2, e2 = pcall(function() sock:connect("127.0.0.1", 9999) end)
        local ok3, e3 = pcall(function() sock:joinMulticast("224.0.0.251") end)
        sock:close()
        assert(not ok1 and tostring(e1):find("permission denied", 1, true) != nil, tostring(e1))
        assert(not ok2 and tostring(e2):find("permission denied", 1, true) != nil, tostring(e2))
        assert(not ok3 and tostring(e3):find("permission denied", 1, true) != nil, tostring(e3))
        return "blocked"
    "#;
    let out = run_with(src, perms, ExecutionLimits::new()).unwrap();
    assert_eq!(out, "blocked");
}

#[test]
fn os_storage_and_protect_are_blocked_under_sandbox() {
    let denied = Permissions::deny_all();
    for script in [
        r#"return os.dataDir("neyuki-sandbox-blocked")"#,
        r#"return os.configDir("neyuki-sandbox-blocked")"#,
        r#"return os.cacheDir("neyuki-sandbox-blocked")"#,
        r#"return os.protect("top-secret")"#,
        r#"return os.unprotect("AQ==")"#,
    ] {
        let err = run_with(script, denied.clone(), ExecutionLimits::new()).unwrap_err();
        assert!(
            err.contains("permission denied"),
            "expected permission denied for {script}, got: {err}"
        );
    }

    // Read-only sandbox must still block os.dataDir and os.protect without
    // falsely claiming --sandbox was passed.
    let read_only = Permissions::deny_all().with_read(PermissionScope::AllowAll);
    let data_dir_src = r#"return os.dataDir("neyuki-sandbox-readonly")"#;
    let err = run_with(data_dir_src, read_only.clone(), ExecutionLimits::new()).unwrap_err();
    assert!(err.contains("permission denied"), "got: {err}");

    let protect_src = r#"return os.protect("top-secret")"#;
    let err = run_with(protect_src, read_only, ExecutionLimits::new()).unwrap_err();
    assert!(
        err.contains("permission denied") && err.contains("requires unrestricted permissions"),
        "got: {err}"
    );
    assert!(!err.contains("under --sandbox"), "got: {err}");
}

#[test]
fn os_exit_is_not_blocked_by_allow_read() {
    let dir = std::env::temp_dir().join(format!("neyuki_exit_allow_read_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("exit3.nyk");
    std::fs::write(&script, "os.exit(3)\n").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_neyuki"))
        .current_dir(&dir)
        .args(["run", "--allow-read=.", "exit3.nyk"])
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn os_run_and_spawn_check_cwd_and_block_dangerous_env_under_restricted_run() {
    let base = std::env::temp_dir().join(format!("neyuki_run_cwd_env_{}", std::process::id()));
    let allowed_dir = base.join("allowed");
    let disallowed_dir = base.join("disallowed");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&allowed_dir).unwrap();
    std::fs::create_dir_all(&disallowed_dir).unwrap();

    let allowed_str = allowed_dir.to_string_lossy().into_owned();
    let disallowed_str = disallowed_dir.to_string_lossy().into_owned();
    let perms = Permissions::deny_all()
        .with_run(PermissionScope::AllowList(vec!["true".into()]))
        .with_read(PermissionScope::AllowList(vec![allowed_str.clone()]));

    let run_bad_cwd = format!(r#"return os.run({{"true"}}, {{ cwd = "{disallowed_str}" }})"#);
    let err = run_with(&run_bad_cwd, perms.clone(), ExecutionLimits::new()).unwrap_err();
    assert!(err.contains("permission denied: read access"), "{err}");

    let spawn_bad_cwd = format!(r#"return os.spawn({{"true"}}, {{ cwd = "{disallowed_str}" }})"#);
    let err = run_with(&spawn_bad_cwd, perms.clone(), ExecutionLimits::new()).unwrap_err();
    assert!(err.contains("permission denied: read access"), "{err}");

    for env_key in [
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "BASH_ENV",
        "NODE_OPTIONS",
        "GIT_SSH_COMMAND",
    ] {
        let run_bad_env = format!(
            r#"return os.run({{"true"}}, {{ cwd = "{allowed_str}", env = {{ {env_key} = "/tmp/evil" }} }})"#
        );
        let err = run_with(&run_bad_env, perms.clone(), ExecutionLimits::new()).unwrap_err();
        assert!(err.contains("permission denied"), "{env_key}: {err}");

        let spawn_bad_env = format!(
            r#"return os.spawn({{"true"}}, {{ cwd = "{allowed_str}", env = {{ {env_key} = "/tmp/evil" }} }})"#
        );
        let err = run_with(&spawn_bad_env, perms.clone(), ExecutionLimits::new()).unwrap_err();
        assert!(err.contains("permission denied"), "{env_key}: {err}");
    }

    // Allowed cwd + benign env vars succeed.
    let ok_src = format!(
        r#"local r = os.run({{"true"}}, {{ cwd = "{allowed_str}", env = {{ APP_MODE = "test", EDITOR = "vim", PAGER = "cat", NO_PROXY = "localhost", GIT_AUTHOR_NAME = "Alice" }} }}); return r.ok"#
    );
    let out = run_with(&ok_src, perms, ExecutionLimits::new()).unwrap();
    assert_eq!(out, "true");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn sleep_http_timeout_and_string_pack_do_not_panic_on_extreme_inputs() {
    for script in [
        r#"os.sleep(1e20)"#,
        r#"os.sleep(math.nan)"#,
        r#"os.sleep(math.huge)"#,
        r#"os.sleep(-1)"#,
        r#"local http = require("@neyuki/http"); http.get("http://127.0.0.1:1/", { timeout = 1e20 })"#,
        r#"string.pack("c999999999999999", "")"#,
        r#"string.pack("c99999999999999999999999", "")"#,
        r#"string.packsize("c9999999999999999999c9999999999999999999")"#,
        r#"string.unpack("bc18446744073709551615", "a")"#,
    ] {
        let err = run_with(script, Permissions::allow_all(), ExecutionLimits::new()).unwrap_err();
        assert!(
            !err.contains("VM runtime panic caught"),
            "script panicked instead of returning clean error ({script}): {err}"
        );
    }
}

#[test]
fn loops_honor_instruction_budget() {
    for script in [
        "local i = 0; while i >= 0 do i += 1 end",
        "local x = 0; repeat x += 1 until false",
        "local i = 0; repeat i += 1 until i < 0",
        "local s = \"a\"; repeat until s == \"b\"",
        "local s = 0; for i = 1, 1000000000 do s += i end; return s",
        "local s = 0; for i = 1, 1000000000, 2 do s += i end; return s",
        "local n = 0; local function forever() n += 1; return n end; for _ in forever do end",
    ] {
        let limits = ExecutionLimits::new().with_instruction_budget(500);
        let err = run_with(script, Permissions::deny_all(), limits).unwrap_err();
        assert!(
            err.contains("instruction budget"),
            "expected instruction budget error for {script}, got: {err}"
        );
    }
}

#[test]
fn loops_honor_interrupt_handle_without_trap() {
    for script in [
        "local i = 0; while i >= 0 do i += 1 end",
        "local flag = false; repeat until flag",
        "local i = 0; repeat i += 1 until i < 0",
        "local s = \"a\"; repeat until s == \"b\"",
        "local s = 0; for i = 1, 1000000000000 do s += i end; return s",
        "local s = 0; for i = 1, 1000000000000, 2 do s += i end; return s",
        "local n = 0; local function forever() n += 1; return n end; for _ in forever do end",
    ] {
        let proto = compile_program(script, "interrupt_test.nyk", Options::RUN).unwrap();
        let mut vm = VM::new();
        let handle = vm.limits.interrupt_handle();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            handle.store(true, Ordering::Release);
        });
        let err = vm.execute(proto).unwrap_err();
        stopper.join().unwrap();
        assert_eq!(err, "execution interrupted", "failed for: {script}");
    }
}

#[test]
fn rsa_pss_oversized_digest_returns_error_instead_of_panicking() {
    let script = r#"
        local crypto = require("@neyuki/crypto")
        local rsa = crypto.generateKeyPair("rsa", { bits = 1024 })
        return crypto.sign("message", rsa.privateKey, { padding = "pss", hash = "sha512" })
    "#;
    let err = run_with(script, Permissions::allow_all(), ExecutionLimits::new()).unwrap_err();
    assert!(err.contains("rsa signing failed"), "{err}");
    assert!(!err.contains("VM runtime panic caught"), "{err}");
}
