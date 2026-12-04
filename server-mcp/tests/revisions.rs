mod support;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use silverbullet_server::multi::config::SpaceConfig;
use support::{mcp_client, post_form, send, Fixture, Reply, HOST};

fn space(fixture: &Fixture, name: &str, mode: &str) -> String {
    let config: SpaceConfig = serde_json::from_value(json!({
        "name": name, "folder": name, "binding": {"prefix": format!("/{name}")},
        "access": "none", "revisions": mode,
        "members": {"writer-one": {"role":"write"}, "reader": {"role":"read"}}
    }))
    .unwrap();
    fixture.create_seeded(config)
}

async fn mcp(app: &Router, token: &str, method: &str, params: Value) -> Reply {
    send(
        app,
        Request::post("/.mcp")
            .header("host", HOST)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(
                json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}).to_string(),
            ))
            .unwrap(),
    )
    .await
}

async fn call(app: &Router, token: &str, name: &str, mut args: Value, space: &str) -> Value {
    args["space"] = json!(space);
    let reply = mcp(
        app,
        token,
        "tools/call",
        json!({"name":name, "arguments":args}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.body["result"].clone()
}

fn ok(result: &Value) -> &Value {
    assert_ne!(result["isError"], true, "{result}");
    &result["structuredContent"]
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(root: &Path, subject: &str) -> String {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", subject]);
    git(root, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn managed_history_is_scoped_bounded_and_compatible() {
    let fixture = Fixture::new();
    let alpha = space(&fixture, "alpha", "managed");
    let _other = space(&fixture, "other", "managed");
    let disabled = space(&fixture, "disabled", "disabled");
    let no_repo = space(&fixture, "no-repo", "unmanaged");
    let root = fixture.root().join("alpha");
    let oauth = fixture.oauth();
    let app = fixture.app(&oauth);
    let client = mcp_client(&app).await;
    let token = client
        .connect(&app, &oauth, "writer-one", &[&alpha, &disabled, &no_repo])
        .await;
    let bearer = token["access_token"].as_str().unwrap();
    let listing = mcp(&app, bearer, "tools/list", json!({})).await;
    assert_eq!(listing.status, StatusCode::OK);
    let tools = listing.body["result"]["tools"].as_array().unwrap();
    for name in [
        "help",
        "read",
        "write",
        "edit",
        "search",
        "lua",
        "screenshot",
        "history",
        "read_revision",
        "diff",
    ] {
        assert!(tools.iter().any(|t| t["name"] == name), "{name}");
    }
    let page = "SOP/Café";
    let text = "## Original\r\nCafé 蒸気\r\n";
    let start = Instant::now();
    let created = call(
        &app,
        bearer,
        "write",
        json!({"page":page,"content":text}),
        &alpha,
    )
    .await;
    assert_ne!(created["isError"], true, "{created}");
    // Real managed watcher and debounce, independent of the manual snapshots below.
    let initial = tokio::time::timeout(Duration::from_secs(48), async {
        loop {
            let hash = git(
                &root,
                &["log", "--all", "-1", "--format=%H", "--", "SOP/Café.md"],
            );
            if !hash.is_empty() {
                break hash;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("managed automatic commit");
    println!("automatic_commit_ms={}", start.elapsed().as_millis());
    let path = root.join("SOP/Café.md");
    let current = call(&app, bearer, "read", json!({"page":page}), &alpha).await;
    let revision = ok(&current)["revision"].as_str().unwrap();
    assert!(revision.contains("sha256:"));
    let one = call(
        &app,
        bearer,
        "write",
        json!({"page":page, "content":"first\r\n","ifRevision":revision}),
        &alpha,
    );
    let two = call(
        &app,
        bearer,
        "write",
        json!({"page":page, "content":"second\r\n","ifRevision":revision}),
        &alpha,
    );
    let (one, two) = tokio::join!(one, two);
    assert_ne!(one["isError"] == true, two["isError"] == true);
    let revisions = fixture
        .manager
        .instance(&alpha)
        .unwrap()
        .revisions
        .clone()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            // The filesystem watcher can receive the native save only after
            // the HTTP write has already returned.
            revisions.commit_now();
            let hash = git(&root, &["log", "-1", "--format=%H", "--", "SOP/Café.md"]);
            if hash != initial {
                break hash;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("second commit");

    let start = Instant::now();
    let result = call(
        &app,
        bearer,
        "history",
        json!({"page":page,"limit":1}),
        &alpha,
    )
    .await;
    let row = ok(&result);
    assert_eq!(row["revisions"][0]["revision"], second);
    assert_eq!(row["revisions"][0]["author"], "writer-one");
    assert!(row["revisions"][0]["timestamp"].as_u64().unwrap() > 0);
    assert!(row["revisions"][0].get("summary").is_none());
    assert_eq!(row["next_before"], second);
    println!("history_ms={}", start.elapsed().as_millis());
    let browser_history = send(
        &app,
        Request::get("/alpha/.revisions/SOP/Caf%C3%A9.md")
            .header("host", HOST)
            .header("cookie", fixture.browser_cookie("writer-one"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(browser_history.status, StatusCode::OK);
    assert_eq!(browser_history.body["revisions"][0]["rev"], second);

    let result = call(
        &app,
        bearer,
        "history",
        json!({"page":page,"before":second}),
        &alpha,
    )
    .await;
    assert_eq!(ok(&result)["revisions"][0]["revision"], initial);

    let start = Instant::now();
    let result = call(
        &app,
        bearer,
        "read_revision",
        json!({"page":page,"revision":initial}),
        &alpha,
    )
    .await;
    assert_eq!(ok(&result)["text"], text);
    println!("read_revision_ms={}", start.elapsed().as_millis());
    let slice = call(
        &app,
        bearer,
        "read_revision",
        json!({"page":page,"revision":initial,"offset":2,"limit":1}),
        &alpha,
    )
    .await;
    assert!(ok(&slice)["text"].as_str().unwrap().contains("Café 蒸気"));
    let start = Instant::now();
    let result = call(
        &app,
        bearer,
        "diff",
        json!({"page":page,"from_revision":initial,"to_revision":second}),
        &alpha,
    )
    .await;
    assert!(ok(&result)["text"]
        .as_str()
        .unwrap()
        .contains("-## Original"));
    println!("diff_ms={}", start.elapsed().as_millis());

    for name in [&disabled, &no_repo] {
        let r = call(&app, bearer, "history", json!({"page":"index"}), name).await;
        assert!(r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unavailable"));
    }
    assert_eq!(
        call(&app, bearer, "history", json!({"page":"index"}), "other").await["isError"],
        true
    );
    // Even a grant that lists this space may not bypass the caller's current Write level.
    let (reader, _) = fixture.grant_caller("reader", &[&alpha]);
    assert_eq!(
        call(&app, &reader, "history", json!({"page":page}), &alpha).await["isError"],
        true
    );
    let direct = send(
        &app,
        Request::get("/alpha/.revisions/index.md?exact_page=1")
            .header("host", HOST)
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(matches!(
        direct.status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));

    for bad in [
        "../SOP/Café",
        ".git/config.md",
        "SOP/.hidden.md",
        "picture.png",
        "/index",
        "dir\\entry",
    ] {
        assert_eq!(
            call(&app, bearer, "history", json!({"page":bad}), &alpha).await["isError"],
            true,
            "{bad}"
        );
    }
    for bad in [
        "HEAD",
        "WORKING",
        "HEAD~1",
        revision,
        "a",
        "0123456789012345678901234567890123456789:",
    ] {
        assert_eq!(
            call(
                &app,
                bearer,
                "read_revision",
                json!({"page":page,"revision":bad}),
                &alpha
            )
            .await["isError"],
            true,
            "{bad}"
        );
    }

    std::fs::rename(&path, root.join("Renamed.md")).unwrap();
    std::fs::write(root.join(".hidden.md"), "private fixture").unwrap();
    let renamed = commit(
        &root,
        "includes .hidden.md and synthetic confidential subject",
    );
    let history = call(&app, bearer, "history", json!({"page":"Renamed"}), &alpha).await;
    let metadata = ok(&history).to_string();
    assert!(!metadata.contains(".hidden.md"));
    assert!(!metadata.contains("synthetic confidential subject"));
    assert!(!metadata.contains("fixture@example.invalid"));
    let previous_name = call(
        &app,
        bearer,
        "read_revision",
        json!({"page":page,"revision":second}),
        &alpha,
    )
    .await;
    assert!(ok(&previous_name)["text"].as_str().is_some());
    let old_renamed = call(
        &app,
        bearer,
        "read_revision",
        json!({"page":"Renamed","revision":second}),
        &alpha,
    )
    .await;
    assert_eq!(old_renamed["isError"], true);
    let new_history = call(&app, bearer, "history", json!({"page":"Renamed"}), &alpha).await;
    assert_eq!(ok(&new_history)["revisions"].as_array().unwrap().len(), 1);
    std::fs::rename(root.join(".hidden.md"), root.join("Visible.md")).unwrap();
    std::fs::remove_file(root.join("Renamed.md")).unwrap();
    let deleted = commit(&root, "delete fixture");
    let former_hidden = call(
        &app,
        bearer,
        "read_revision",
        json!({"page":"Visible","revision":renamed}),
        &alpha,
    )
    .await;
    assert_eq!(former_hidden["isError"], true);
    assert_eq!(
        call(
            &app,
            bearer,
            "read_revision",
            json!({"page":"Renamed","revision":deleted}),
            &alpha
        )
        .await["isError"],
        true
    );
    let removal = call(
        &app,
        bearer,
        "diff",
        json!({"page":"Renamed","from_revision":renamed,"to_revision":deleted}),
        &alpha,
    )
    .await;
    assert!(ok(&removal)["text"]
        .as_str()
        .unwrap()
        .contains("deleted file mode"));

    std::fs::write(root.join("Wide.md"), "original").unwrap();
    let small = commit(&root, "small fixture");
    std::fs::write(root.join("Wide.md"), "café long line\r\n".repeat(8500)).unwrap();
    let large = commit(&root, "wide fixture");
    let read = call(
        &app,
        bearer,
        "read_revision",
        json!({"page":"Wide","revision":large}),
        &alpha,
    )
    .await;
    assert_eq!(ok(&read)["truncated"], true);
    let diff = call(
        &app,
        bearer,
        "diff",
        json!({"page":"Wide","from_revision":small,"to_revision":large}),
        &alpha,
    )
    .await;
    assert_eq!(ok(&diff)["truncated"], true);
    assert!(ok(&diff)["text"].as_str().unwrap().len() <= 100_000);
    std::fs::write(root.join("Wide.md"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let over_limit = commit(&root, "oversized fixture");
    assert_eq!(
        call(
            &app,
            bearer,
            "read_revision",
            json!({"page":"Wide","revision":over_limit}),
            &alpha
        )
        .await["isError"],
        true
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/private/fixture-secret", root.join("Link.md")).unwrap();
        let link = commit(&root, "symlink fixture");
        let result = call(
            &app,
            bearer,
            "read_revision",
            json!({"page":"Link","revision":link}),
            &alpha,
        )
        .await;
        assert_eq!(result["isError"], true);
        assert!(!result.to_string().contains("fixture-secret"));
    }

    let branch = git(&root, &["branch", "--show-current"]);
    git(&root, &["switch", "-qc", "unrelated"]);
    std::fs::write(root.join("Visible.md"), "off-branch fixture").unwrap();
    let unrelated = commit(&root, "unrelated fixture");
    git(&root, &["switch", "-q", &branch]);
    let rejected = call(
        &app,
        bearer,
        "read_revision",
        json!({"page":"Visible","revision":unrelated}),
        &alpha,
    )
    .await;
    assert_eq!(rejected["isError"], true);
    assert!(!rejected.to_string().contains("off-branch fixture"));

    let invalid_limit = call(
        &app,
        bearer,
        "history",
        json!({"page":page,"limit":51}),
        &alpha,
    )
    .await;
    assert_eq!(invalid_limit["isError"], true);
    let role_update = json!({"members":{"writer-one":{"role":"read"},"reader":{"role":"read"}}});
    fixture
        .manager
        .patch(&alpha, role_update.as_object().unwrap().clone())
        .unwrap();
    let stale_role = call(&app, bearer, "history", json!({"page":page}), &alpha).await;
    assert_eq!(stale_role["isError"], true);

    let revoke = post_form(
        &app,
        "/.auth/revoke",
        &[
            ("token", token["refresh_token"].as_str().unwrap()),
            ("client_id", &client.client_id),
        ],
    )
    .await;
    assert_eq!(revoke.status, StatusCode::OK);
    for token in [bearer, "invalid"] {
        let result = mcp(
            &app,
            token,
            "tools/call",
            json!({"name":"history",
            "arguments":{"space":alpha,"page":page}}),
        )
        .await;
        assert_eq!(result.status, StatusCode::UNAUTHORIZED);
    }
    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        if let Some(peak) = status.lines().find(|line| line.starts_with("VmHWM:")) {
            println!("fixture_process_{peak}");
        }
    }
    let objects = git(&root, &["count-objects", "-v"]);
    println!(
        "fixture_git_loose_{}",
        objects
            .lines()
            .find(|l| l.starts_with("size:"))
            .unwrap_or("size: unknown")
    );
}
