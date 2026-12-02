use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use tungstenite::{Message, accept};

use agent_desktop_core::{
    AccessibilityNode, NodeIdentity, NodePresentation,
    snapshot::structured::extract_structured_snapshot,
};

use super::{apply_cdp_fallback, client::CdpOptions};

#[test]
fn explicit_loopback_port_uses_matching_page_and_maps_its_ax_tree() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 1024];
        let _ = stream.read(&mut request).unwrap();
        let targets = json!([
            {
                "id": "inbox",
                "title": "Inbox",
                "url": "https://mail.example/",
                "type": "page",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/inbox")
            },
            {
                "id": "docs",
                "title": "Docs Portal",
                "url": "https://docs.example/",
                "type": "page",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/docs")
            }
        ])
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            targets.len(),
            targets
        );
        stream.write_all(response.as_bytes()).unwrap();

        let (stream, _) = listener.accept().unwrap();
        let mut socket = accept(stream).unwrap();
        let message = socket.read().unwrap();
        let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        assert_eq!(request["method"], "Accessibility.getFullAXTree");
        socket
            .send(Message::Text(
                json!({
                    "id": request["id"],
                    "result": {
                        "nodes": [
                            {
                                "nodeId": "root",
                                "backendDOMNodeId": 1,
                                "role": { "value": "RootWebArea" },
                                "name": { "value": "Docs" },
                                "childIds": ["button"]
                            },
                            {
                                "nodeId": "button",
                                "parentId": "root",
                                "backendDOMNodeId": 42,
                                "role": { "value": "button" },
                                "name": { "value": "Open"}
                            }
                        ]
                    }
                })
                .to_string(),
            ))
            .unwrap();
        let _ = socket.close(None);
    });

    let mut snapshot = thin_chromium_snapshot();
    snapshot.complete = false;
    apply_cdp_fallback(
        &mut snapshot,
        &CdpOptions {
            allow_cdp_fallback: false,
            cdp_port: Some(port),
            cdp_url: None,
        },
        "Docs Portal - Google Chrome",
        10,
        Duration::from_secs(2),
        1.0,
        (0.0, 0.0),
    );
    server.join().unwrap();

    assert_eq!(snapshot.source, "cdp");
    assert!(snapshot.complete);
    assert!(!snapshot.thin_tree);
    assert_eq!(snapshot.controls[0].ref_id, "cdp:42");
    assert_eq!(snapshot.controls[0].name.as_deref(), Some("Open"));
}

#[test]
fn disabled_opt_in_does_not_attempt_a_cdp_connection() {
    let mut snapshot = thin_chromium_snapshot();
    apply_cdp_fallback(
        &mut snapshot,
        &CdpOptions::default(),
        "Docs Portal - Google Chrome",
        10,
        Duration::from_millis(10),
        1.0,
        (0.0, 0.0),
    );

    assert_eq!(snapshot.source, "uia");
    assert!(snapshot.thin_tree);
    assert!(snapshot.cdp_fallback_error.is_none());
    assert!(
        snapshot
            .cdp_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("--remote-debugging-port"))
    );
}

#[test]
fn cdp_connection_failure_preserves_uia_tree_and_reports_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut snapshot = thin_chromium_snapshot();

    apply_cdp_fallback(
        &mut snapshot,
        &CdpOptions {
            allow_cdp_fallback: false,
            cdp_port: Some(port),
            cdp_url: None,
        },
        "Docs Portal - Google Chrome",
        10,
        Duration::from_millis(100),
        1.0,
        (0.0, 0.0),
    );

    assert_eq!(snapshot.source, "uia");
    assert!(snapshot.thin_tree);
    assert!(
        snapshot
            .cdp_fallback_error
            .as_deref()
            .is_some_and(|error| error.contains("Failed to connect"))
    );
    assert!(snapshot.cdp_hint.is_some());
}

#[test]
fn non_page_browser_target_does_not_replace_the_uia_snapshot() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 1024];
        let _ = stream.read(&mut request).unwrap();
        let targets = json!([{
            "id": "browser",
            "title": "Docs Portal",
            "url": "https://docs.example/",
            "type": "browser",
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/id")
        }])
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            targets.len(),
            targets
        )
        .unwrap();
    });

    let mut snapshot = thin_chromium_snapshot();
    apply_cdp_fallback(
        &mut snapshot,
        &CdpOptions {
            allow_cdp_fallback: false,
            cdp_port: Some(port),
            cdp_url: None,
        },
        "Docs Portal - Google Chrome",
        10,
        Duration::from_secs(2),
        1.0,
        (0.0, 0.0),
    );
    server.join().unwrap();

    assert_eq!(snapshot.source, "uia");
    assert!(snapshot.thin_tree);
    assert!(
        snapshot
            .cdp_fallback_error
            .as_deref()
            .is_some_and(|error| error.contains("No debuggable CDP page target"))
    );
}

fn thin_chromium_snapshot() -> agent_desktop_core::StructuredSnapshot {
    let tree = AccessibilityNode {
        ref_id: None,
        role: "window".into(),
        identity: NodeIdentity {
            name: Some("w-7".into()),
            ..Default::default()
        },
        presentation: NodePresentation::default(),
        children_count: Some(1),
        subtree_truncated: false,
        children: vec![AccessibilityNode {
            ref_id: None,
            role: "pane".into(),
            identity: NodeIdentity {
                name: Some("Shell".into()),
                ..Default::default()
            },
            presentation: NodePresentation::default(),
            children_count: Some(0),
            subtree_truncated: false,
            children: vec![],
        }],
    };
    extract_structured_snapshot("w-7", "chrome.exe", None, &tree, 10, true, true)
}
