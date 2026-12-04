//! In-memory image attachments for conversation branches.
use chat_core::conversation::{Content, Conversation};
use chat_providers::{Error, Image, ImageResolver};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Clone)]
struct Blob {
    name: String,
    media_type: String,
    bytes: Arc<Zeroizing<Vec<u8>>>,
}
#[derive(Default, Clone)]
pub struct State {
    blobs: BTreeMap<Uuid, Blob>,
    pending: Vec<Uuid>,
    saved_pending: Option<Vec<Uuid>>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub choosing: Option<Uuid>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub preview_job: Option<(Uuid, Uuid)>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    preview: Option<(Uuid, iced::widget::image::Handle)>,
}
impl State {
    pub fn pending(&self) -> impl Iterator<Item = (Uuid, &str)> {
        self.pending
            .iter()
            .filter_map(|id| self.blobs.get(id).map(|blob| (*id, blob.name.as_str())))
    }
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
    pub fn content(&self) -> Vec<Content> {
        self.pending
            .iter()
            .filter_map(|id| {
                self.blobs.get(id).map(|b| Content::Attachment {
                    id: *id,
                    name: b.name.clone(),
                    media_type: b.media_type.clone(),
                })
            })
            .collect()
    }
    pub fn add(
        &mut self,
        tree: &Conversation,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<Uuid, String> {
        if self.pending.len() >= 16 {
            return Err("每条消息最多 16 张图片 / Up to 16 images per message".into());
        }
        let (id, _) = self.insert_blob(tree, name, bytes)?;
        self.pending.push(id);
        Ok(id)
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub fn add_generated(
        &mut self,
        tree: &Conversation,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<Content, String> {
        let (id, media_type) = self.insert_blob(tree, name.clone(), bytes)?;
        Ok(Content::Attachment {
            id,
            name,
            media_type,
        })
    }
    fn insert_blob(
        &mut self,
        tree: &Conversation,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<(Uuid, String), String> {
        self.prune(tree);
        if name.trim().is_empty()
            || name.len() > 255
            || name
                .chars()
                .any(|c| c.is_control() || c == '/' || c == '\\')
        {
            return Err("文件名无效 / Invalid filename".into());
        }
        let media_type =
            detect_image(&bytes).ok_or("不支持的图片格式 / Unsupported image format")?;
        let total: usize = self.blobs.values().map(|b| b.bytes.len()).sum();
        if bytes.is_empty()
            || total.saturating_add(bytes.len()) > chat_local::bundle::MAX_ATTACHMENT_BYTES
        {
            return Err("图片合计超过 10 MiB / Images exceed 10 MiB total".into());
        }
        let id = Uuid::new_v4();
        self.blobs.insert(
            id,
            Blob {
                name,
                media_type: media_type.into(),
                bytes: Arc::new(Zeroizing::new(bytes)),
            },
        );
        Ok((id, media_type.into()))
    }
    pub fn remove(&mut self, tree: &Conversation, id: Uuid) {
        self.pending.retain(|item| *item != id);
        self.prune(tree);
    }
    pub fn begin_edit(&mut self, tree: &Conversation, id: Uuid) -> Result<(), String> {
        let message = tree.get(id).ok_or("missing message")?;
        let ids: Vec<_> = message
            .content
            .iter()
            .filter_map(|part| match part {
                Content::Attachment { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        if ids.iter().any(|id| !self.blobs.contains_key(id)) {
            return Err("附件不可用 / Attachment unavailable".into());
        }
        self.saved_pending = Some(std::mem::replace(&mut self.pending, ids));
        Ok(())
    }
    pub fn finish_edit(&mut self, tree: &Conversation) {
        self.pending = self.saved_pending.take().unwrap_or_default();
        self.prune(tree);
    }
    pub fn finish_new(&mut self, tree: &Conversation) {
        self.pending.clear();
        self.prune(tree);
    }
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    fn prune(&mut self, tree: &Conversation) {
        let keep: BTreeSet<Uuid> = tree
            .attachments()
            .map(|(id, _, _)| id)
            .chain(self.pending.iter().copied())
            .chain(self.saved_pending.iter().flatten().copied())
            .collect();
        self.blobs.retain(|id, _| keep.contains(id));
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if self
            .preview
            .as_ref()
            .is_some_and(|(id, _)| !self.blobs.contains_key(id))
        {
            self.preview = None;
        }
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub fn preview_bytes(&self, id: Uuid) -> Option<Arc<Zeroizing<Vec<u8>>>> {
        self.blobs.get(&id).map(|blob| blob.bytes.clone())
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub fn preview(&self, id: Uuid) -> Option<iced::widget::image::Handle> {
        self.preview
            .as_ref()
            .filter(|(current, _)| *current == id)
            .map(|(_, handle)| handle.clone())
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub fn set_preview(&mut self, id: Uuid, width: u32, height: u32, pixels: Vec<u8>) {
        if self.blobs.contains_key(&id)
            && (1..=160).contains(&width)
            && (1..=160).contains(&height)
            && pixels.len() == (width as usize) * (height as usize) * 4
        {
            self.preview = Some((
                id,
                iced::widget::image::Handle::from_rgba(width, height, pixels),
            ));
        }
    }
    pub fn make_bundle(&self, tree: &Conversation) -> Result<chat_local::bundle::Bundle, String> {
        let mut bytes = BTreeMap::new();
        for (id, mime, name) in tree.attachments() {
            let blob = self
                .blobs
                .get(&id)
                .ok_or("附件不可用 / Attachment unavailable")?;
            if blob.media_type != mime || blob.name != name {
                return Err("附件信息不一致 / Attachment metadata mismatch".into());
            }
            bytes
                .entry(id)
                .or_insert_with(|| blob.bytes.as_slice().to_vec());
        }
        chat_local::bundle::Bundle::new(tree.clone(), bytes)
    }
    pub fn from_bundle(bundle: chat_local::bundle::Bundle) -> Result<(Conversation, Self), String> {
        let (tree, mut bytes) = bundle.into_parts();
        let mut blobs = BTreeMap::new();
        for (id, mime, name) in tree.attachments() {
            if blobs.contains_key(&id) {
                continue;
            }
            let data = bytes
                .remove(&id)
                .ok_or("附件不可用 / Attachment unavailable")?;
            if detect_image(&data) != Some(mime) {
                return Err("图片格式与声明不符 / Image type mismatch".into());
            }
            blobs.insert(
                id,
                Blob {
                    name: name.into(),
                    media_type: mime.into(),
                    bytes: Arc::new(data),
                },
            );
        }
        Ok((
            tree,
            Self {
                blobs,
                ..Self::default()
            },
        ))
    }
}
impl ImageResolver for State {
    fn resolve(&self, id: Uuid) -> Result<Image, Error> {
        let b = self.blobs.get(&id).ok_or(Error::AttachmentUnavailable)?;
        Ok(Image {
            media_type: b.media_type.clone(),
            bytes: b.bytes.as_slice().to_vec(),
        })
    }
}
fn detect_image(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Chat, ConnectionChoice, Message, StorageChoice, update};
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nexample";
    #[test]
    fn image_draft_edit_branches_and_bundle_restore_keep_bytes() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            connection: ConnectionChoice::Byok,
            ..Chat::default()
        };
        let _ = update(&mut chat, Message::Key("test-key".into()));
        chat.images
            .add(&chat.conversation, "one.png".into(), PNG.to_vec())
            .unwrap();
        let original_image = chat.images.pending().next().unwrap().0;
        chat.draft = iced::widget::text_editor::Content::with_text("What is this?");
        let _ = update(&mut chat, Message::Send);
        crate::text_budget::approve_current_for_test(&mut chat);
        let _ = update(&mut chat, Message::Retry);
        assert!(chat.pending);
        let root = chat.cursor.leaf().unwrap();
        assert!(
            chat.conversation.get(root).unwrap().content.iter().any(
                |part| matches!(part, Content::Attachment { id, .. } if *id == original_image)
            )
        );
        assert_eq!(chat.images.resolve(original_image).unwrap().bytes, PNG);
        let _ = update(&mut chat, Message::Completed(Ok("answer".into())));
        chat.images
            .add(&chat.conversation, "draft.png".into(), PNG.to_vec())
            .unwrap();
        let draft_image = chat.images.pending().next().unwrap().0;
        let _ = update(&mut chat, Message::Edit(root));
        assert_eq!(chat.images.pending().next().unwrap().0, original_image);
        let _ = update(&mut chat, Message::CancelEdit);
        assert_eq!(chat.images.pending().next().unwrap().0, draft_image);
        let _ = update(&mut chat, Message::Edit(root));
        chat.draft = iced::widget::text_editor::Content::with_text("Changed question");
        let _ = update(&mut chat, Message::Send);
        let edited = chat.cursor.leaf().unwrap();
        assert_ne!(root, edited);
        assert!(
            chat.conversation.get(edited).unwrap().content.iter().any(
                |part| matches!(part, Content::Attachment { id, .. } if *id == original_image)
            )
        );
        assert_eq!(chat.images.pending().next().unwrap().0, draft_image);
        let bundle = chat.images.make_bundle(&chat.conversation).unwrap();
        let mut loaded_chat = Chat::default();
        let _ = update(
            &mut loaded_chat,
            Message::LocalLoaded(Ok(chat_local::archive::ConversationSnapshot::Bundle(
                bundle.clone(),
            ))),
        );
        assert_eq!(loaded_chat.conversation, chat.conversation);
        assert_eq!(
            loaded_chat.images.resolve(original_image).unwrap().bytes,
            PNG
        );
        let (tree, restored) = State::from_bundle(bundle).unwrap();
        assert_eq!(tree, chat.conversation);
        assert_eq!(restored.resolve(original_image).unwrap().bytes, PNG);
        assert!(restored.resolve(draft_image).is_err()); // Drafts are not part of snapshots.
        chat.pending = false;
        let _ = update(&mut chat, Message::StorageChanged(StorageChoice::Synced));
        assert_eq!(chat.storage, StorageChoice::Synced);
        let _ = update(
            &mut chat,
            Message::ConnectionChanged(ConnectionChoice::LocalServer),
        );
        assert_eq!(chat.connection, ConnectionChoice::LocalServer);
        // A server image request requires an authenticated, image-capable route.
        let _ = update(&mut chat, Message::Retry);
        assert!(!chat.pending);
        assert!(chat.status.contains("Sign in and fetch the server model"));
    }
    #[test]
    fn unsupported_or_oversized_images_are_rejected_without_state_change() {
        let mut state = State::default();
        let tree = Conversation::new("x");
        assert!(
            state
                .add(&tree, "bad.txt".into(), b"not an image".to_vec())
                .is_err()
        );
        assert!(state.add(&tree, "../bad.png".into(), PNG.to_vec()).is_err());
        let mut large = vec![0; chat_local::bundle::MAX_ATTACHMENT_BYTES + 1];
        large[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(state.add(&tree, "big.png".into(), large).is_err());
        assert!(!state.has_pending());
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn preview_failure_and_stale_results_never_replace_original() {
        let mut chat = Chat::default();
        let id = chat
            .images
            .add(&chat.conversation, "test.png".into(), PNG.to_vec())
            .unwrap();
        let _task = update(&mut chat, Message::PreviewImage(id));
        let (_, job) = chat.images.preview_job.unwrap();
        let _ = update(
            &mut chat,
            Message::ImagePreviewed(id, job, Err("invalid image".into())),
        );
        assert!(chat.images.preview(id).is_none());
        assert_eq!(chat.images.resolve(id).unwrap().bytes, PNG);
        assert!(chat.status.contains("Original image unchanged"));
        let _ = update(
            &mut chat,
            Message::ImagePreviewed(id, job, Ok((1, 1, vec![1, 2, 3, 4]))),
        );
        assert!(chat.images.preview(id).is_none());
        chat.images.preview_job = Some((id, job));
        let _ = update(
            &mut chat,
            Message::ImagePreviewed(id, job, Ok((1, 1, vec![1, 2, 3, 4]))),
        );
        assert!(chat.images.preview(id).is_some());
        chat.images.remove(&chat.conversation, id);
        assert!(chat.images.preview(id).is_none());
    }
}
