//! Loopback HTTP protocol exercise. No real credentials or remote service.
use chat_client::DevelopmentClient;
use chat_core::conversation::{Content, Conversation, MemoryPolicy, Role};
use chat_local::bundle::Bundle;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::TcpListener,
};
use uuid::Uuid;

#[tokio::test]
async fn bundle_round_trip_uses_versioned_binary_endpoints_and_strips_share_authority() {
    let mut tree = Conversation::new("binary test");
    let attachment = Uuid::new_v4();
    tree.append(
        None,
        Role::User,
        vec![
            Content::Text {
                text: "private question".into(),
            },
            Content::Attachment {
                id: attachment,
                media_type: "image/png".into(),
                name: "photo.png".into(),
            },
        ],
        MemoryPolicy {
            read: true,
            write: true,
        },
    )
    .unwrap();
    let original_id = tree.id;
    let data = b"fake-attachment-bytes".to_vec();
    let bundle = Bundle::new(tree, BTreeMap::from([(attachment, data.clone())])).unwrap();
    let encoded = bundle.encode().unwrap().to_vec();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload = encoded.clone();
    let server = std::thread::spawn(move || {
        for step in 0..4 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let header_end = loop {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buf[..n]);
                if let Some(i) = request.windows(4).position(|x| x == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let header = String::from_utf8(request[..header_end].to_vec())
                .unwrap()
                .to_ascii_lowercase();
            let len = header
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap_or("0")
                .parse::<usize>()
                .unwrap();
            while request.len() - header_end < len {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buf[..n]);
            }
            assert!(header.contains("authorization: bearer session-test"));
            let (status, content_type, revision, body) = match step {
                0 => {
                    assert!(
                        header
                            .starts_with(&format!("put /api/conversations/{original_id}/bundle "))
                    );
                    assert!(header.contains("content-type: application/octet-stream"));
                    assert!(header.contains("x-chat-expected-revision: new"));
                    assert_eq!(&request[header_end..], payload);
                    (
                        "200 OK",
                        "application/json",
                        None,
                        b"{\"revision\":0}".to_vec(),
                    )
                }
                1 => {
                    assert!(
                        header
                            .starts_with(&format!("get /api/conversations/{original_id}/bundle "))
                    );
                    (
                        "200 OK",
                        "application/octet-stream",
                        Some("0"),
                        payload.clone(),
                    )
                }
                2 => {
                    assert!(header.starts_with("post /api/shares/open-bundle "));
                    assert!(header.contains("content-type: application/json"));
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&request[header_end..])
                            .unwrap()["token"],
                        "share-test"
                    );
                    ("200 OK", "application/octet-stream", None, payload.clone())
                }
                _ => {
                    assert!(header.contains("x-chat-expected-revision: 0"));
                    ("409 Conflict", "application/json", None, Vec::new())
                }
            };
            write!(socket,"HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",body.len()).unwrap();
            if let Some(revision) = revision {
                write!(socket, "X-Chat-Revision: {revision}\r\n").unwrap();
            }
            socket.write_all(b"\r\n").unwrap();
            socket.write_all(&body).unwrap();
        }
    });
    let client = DevelopmentClient::new(port).unwrap();
    assert_eq!(
        client
            .save_bundle("session-test", &bundle, None)
            .await
            .unwrap(),
        0
    );
    let (loaded, revision) = client
        .load_bundle("session-test", original_id)
        .await
        .unwrap();
    assert_eq!(revision, 0);
    assert_eq!(loaded.attachment(attachment), Some(data.as_slice()));
    let shared = client
        .open_share_bundle("share-test", Some("session-test"))
        .await
        .unwrap();
    assert_ne!(shared.conversation().id, original_id);
    assert_eq!(shared.attachment(attachment), Some(data.as_slice()));
    assert!(
        shared
            .conversation()
            .children(None)
            .into_iter()
            .all(|m| !m.memory.read && !m.memory.write && m.skill.is_none())
    );
    assert!(
        client
            .save_bundle("session-test", &bundle, Some(0))
            .await
            .unwrap_err()
            .contains("conflict")
    );
    server.join().unwrap();
}
