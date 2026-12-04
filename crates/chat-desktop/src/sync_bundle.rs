//! Complete native sync/share bundles. The caller owns UI lifecycle and must
//! recheck session, mode, draft and selection when an asynchronous operation
//! returns, before replacing the current chat or announcing it as saved.
use super::{Chat, StorageChoice, images};
use chat_client::DevelopmentClient;
use chat_core::conversation::Conversation;
use chat_local::bundle::Bundle;
use uuid::Uuid;
use zeroize::Zeroizing;

/// State that a destructive replacement must leave untouched until confirmed.
#[derive(Clone)]
pub(crate) struct ReplacementGuard {
    session: Option<Uuid>,
    tree: Conversation,
    encoded: Zeroizing<Vec<u8>>,
    pending: Vec<(Uuid, String)>,
    draft: String,
    leaf: Option<Uuid>,
    storage: StorageChoice,
}
impl ReplacementGuard {
    pub(crate) fn capture(chat: &Chat) -> Result<Self, String> {
        Ok(Self {
            session: chat.sync_session.as_ref().map(|session| session.id),
            tree: chat.conversation.clone(),
            encoded: chat.images.make_bundle(&chat.conversation)?.encode()?,
            pending: chat
                .images
                .pending()
                .map(|(id, name)| (id, name.to_owned()))
                .collect(),
            draft: chat.draft.text(),
            leaf: chat.cursor.leaf(),
            storage: chat.storage,
        })
    }
    pub(crate) fn matches(&self, chat: &Chat) -> bool {
        self.session == chat.sync_session.as_ref().map(|session| session.id)
            && self.tree == chat.conversation
            && chat
                .images
                .make_bundle(&chat.conversation)
                .and_then(|b| b.encode())
                .is_ok_and(|bytes| bytes.as_slice() == self.encoded.as_slice())
            && self.pending
                == chat
                    .images
                    .pending()
                    .map(|(id, name)| (id, name.to_owned()))
                    .collect::<Vec<_>>()
            && self.draft == chat.draft.text()
            && self.leaf == chat.cursor.leaf()
            && self.storage == chat.storage
            && chat.editing.is_none()
    }
}

/// Immutable snapshot of the exact tree and image bytes approved for saving.
#[derive(Clone)]
pub(crate) struct PreparedSave {
    session: Uuid,
    bundle: Bundle,
    encoded: Zeroizing<Vec<u8>>,
    revision: Option<i64>,
}
impl PreparedSave {
    pub(crate) fn new(
        session: Uuid,
        tree: &Conversation,
        images: &images::State,
        revision: Option<(Uuid, i64)>,
    ) -> Result<Self, String> {
        let revision = match revision {
            Some((id, revision)) if id == tree.id && revision >= 0 => Some(revision),
            Some((id, _)) if id == tree.id => return Err("invalid revision".into()),
            _ => None,
        };
        let bundle = images.make_bundle(tree)?;
        let encoded = bundle.encode()?;
        Ok(Self {
            session,
            bundle,
            encoded,
            revision,
        })
    }
    pub(crate) fn session(&self) -> Uuid {
        self.session
    }
    pub(crate) fn conversation(&self) -> &Conversation {
        self.bundle.conversation()
    }
    /// A conversation comparison alone does not establish that its attachment
    /// bytes are unchanged. Compare the validated complete bundle too.
    pub(crate) fn matches(
        &self,
        session: Uuid,
        tree: &Conversation,
        images: &images::State,
    ) -> bool {
        session == self.session
            && tree == self.bundle.conversation()
            && images
                .make_bundle(tree)
                .and_then(|b| b.encode())
                .is_ok_and(|bytes| bytes.as_slice() == self.encoded.as_slice())
    }
    /// A network error can mean the server committed the snapshot; callers
    /// must reload the server version before attempting another overwrite.
    pub(crate) async fn save(
        &self,
        client: &DevelopmentClient,
        token: &str,
    ) -> Result<SavedSnapshot, String> {
        let revision = client
            .save_bundle(token, &self.bundle, self.revision)
            .await?;
        Ok(SavedSnapshot {
            prepared: self.clone(),
            revision,
        })
    }
}
/// Known server revision paired with the exact bytes that were sent.
#[derive(Clone)]
pub(crate) struct SavedSnapshot {
    pub(crate) prepared: PreparedSave,
    pub(crate) revision: i64,
}
impl SavedSnapshot {
    pub(crate) fn matches(
        &self,
        session: Uuid,
        tree: &Conversation,
        images: &images::State,
    ) -> bool {
        self.prepared.matches(session, tree, images)
    }
}

/// Verified, complete tree and image state. Both fields must be installed
/// together after rechecking the initiating session and local draft.
#[derive(Clone)]
pub(crate) struct LoadedSnapshot {
    pub(crate) conversation: Conversation,
    pub(crate) images: images::State,
    pub(crate) revision: i64,
}
pub(crate) async fn load(
    client: &DevelopmentClient,
    token: &str,
    id: Uuid,
) -> Result<LoadedSnapshot, String> {
    let (bundle, revision) = client.load_bundle(token, id).await?;
    let (tree, images) = images::State::from_bundle(bundle)?;
    // Prior permissions must never silently authorize a newly loaded session.
    Ok(LoadedSnapshot {
        conversation: tree.without_memory_permissions(),
        images,
        revision,
    })
}
/// Shares are imported with a new ID and stripped authority by chat-client.
/// The caller must set temporary mode and clear any current sync revision.
pub(crate) async fn open_share(
    client: &DevelopmentClient,
    token: &str,
    session: Option<&str>,
) -> Result<(Conversation, images::State), String> {
    images::State::from_bundle(client.open_share_bundle(token, session).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::{Content, MemoryPolicy, Role};
    #[tokio::test]
    async fn save_and_load_bundle_through_loopback_http() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let session = Uuid::new_v4();
        let mut tree = Conversation::new("test");
        let mut images = images::State::default();
        let id = images
            .add(
                &tree,
                "image.png".into(),
                b"\x89PNG\r\n\x1a\nimage".to_vec(),
            )
            .unwrap();
        tree.append(
            None,
            Role::User,
            images.content(),
            MemoryPolicy {
                read: true,
                write: true,
            },
        )
        .unwrap();
        images.finish_new(&tree);
        let prepared = PreparedSave::new(session, &tree, &images, None).unwrap();
        let bytes = images
            .make_bundle(&tree)
            .unwrap()
            .encode()
            .unwrap()
            .to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for i in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut input = Vec::new();
                let end = loop {
                    let mut chunk = [0; 4096];
                    let n = socket.read(&mut chunk).unwrap();
                    assert!(n > 0);
                    input.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = input.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&input[..end]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|s| s.strip_prefix("content-length: "))
                    .unwrap_or("0")
                    .parse::<usize>()
                    .unwrap();
                while input.len() - end < len {
                    let mut chunk = [0; 4096];
                    let n = socket.read(&mut chunk).unwrap();
                    assert!(n > 0);
                    input.extend_from_slice(&chunk[..n]);
                }
                let (ctype, body) = if i == 0 {
                    assert!(head.contains("x-chat-expected-revision: new"));
                    assert_eq!(&input[end..], bytes);
                    ("application/json", b"{\"revision\":0}".to_vec())
                } else {
                    ("application/octet-stream", bytes.clone())
                };
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nX-Chat-Revision: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
                socket.write_all(&body).unwrap();
            }
        });
        let client = DevelopmentClient::new(port).unwrap();
        let saved = prepared.save(&client, "fake-session").await.unwrap();
        assert!(saved.matches(session, &tree, &images));
        let restored = load(&client, "fake-session", tree.id).await.unwrap();
        assert_eq!(restored.revision, 0);
        assert!(!restored.conversation.children(None)[0].memory.read);
        assert_eq!(
            restored
                .images
                .make_bundle(&restored.conversation)
                .unwrap()
                .attachment(id),
            Some(&b"\x89PNG\r\n\x1a\nimage"[..])
        );
        server.join().unwrap();
    }

    #[test]
    fn save_preparation_binds_tree_session_and_attachment_contents() {
        let session = Uuid::new_v4();
        let mut tree = Conversation::new("snapshot");
        let mut images = images::State::default();
        let id = images
            .add(&tree, "one.png".into(), b"\x89PNG\r\n\x1a\nimage".to_vec())
            .unwrap();
        let content = images.content();
        let leaf = tree
            .append(
                None,
                Role::User,
                content,
                MemoryPolicy {
                    read: true,
                    write: true,
                },
            )
            .unwrap();
        images.finish_new(&tree);
        let prepared = PreparedSave::new(session, &tree, &images, Some((tree.id, 4))).unwrap();
        assert_eq!(prepared.revision, Some(4));
        assert!(prepared.matches(session, &tree, &images));
        assert!(!prepared.matches(Uuid::new_v4(), &tree, &images));
        let mut changed = tree.clone();
        changed
            .append(
                Some(leaf),
                Role::Assistant,
                vec![Content::Text {
                    text: "later".into(),
                }],
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        assert!(!prepared.matches(session, &changed, &images));
        let missing = images::State::default();
        assert!(!prepared.matches(session, &tree, &missing));
        assert!(PreparedSave::new(session, &tree, &missing, None).is_err());
        assert!(PreparedSave::new(session, &tree, &images, Some((tree.id, -1))).is_err());
        assert_eq!(
            prepared.bundle.attachment(id),
            Some(&b"\x89PNG\r\n\x1a\nimage"[..])
        );
    }
}
