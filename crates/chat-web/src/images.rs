//! Ephemeral browser attachments. Bytes are kept across all conversation branches.
use chat_core::conversation::{Content, Conversation};
use chat_providers::{Error, Image, ImageResolver};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;
use zeroize::Zeroizing;

pub const MAX_BYTES: usize = 10 * 1024 * 1024;
#[derive(Clone)]
struct Blob {
    name: String,
    media_type: &'static str,
    bytes: Arc<Zeroizing<Vec<u8>>>,
}
#[derive(Clone, Default)]
pub struct Images {
    blobs: BTreeMap<Uuid, Blob>,
    pending: Vec<Uuid>,
    saved: Option<Vec<Uuid>>,
}
impl Images {
    pub fn pending(&self) -> Vec<(Uuid, String)> {
        self.pending
            .iter()
            .filter_map(|id| self.blobs.get(id).map(|b| (*id, b.name.clone())))
            .collect()
    }
    pub fn content(&self) -> Vec<Content> {
        self.pending
            .iter()
            .filter_map(|id| {
                self.blobs.get(id).map(|b| Content::Attachment {
                    id: *id,
                    name: b.name.clone(),
                    media_type: b.media_type.into(),
                })
            })
            .collect()
    }
    /// Validate dimensions before handing local attachment bytes to the browser decoder.
    /// This does not dereference URLs or change the original attachment.
    pub fn preview(&self, id: Uuid) -> Result<Image, Error> {
        let image = self.resolve(id)?;
        let format = match image.media_type.as_str() {
            "image/png" => image::ImageFormat::Png,
            "image/jpeg" => image::ImageFormat::Jpeg,
            "image/gif" => image::ImageFormat::Gif,
            "image/webp" => image::ImageFormat::WebP,
            _ => return Err(Error::UnsupportedAttachment),
        };
        let mut reader =
            image::ImageReader::with_format(std::io::Cursor::new(&image.bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        let (width, height) = reader.into_dimensions().map_err(|_| Error::InvalidInput)?;
        if width == 0
            || height == 0
            || width > 4096
            || height > 4096
            || u64::from(width) * u64::from(height) > 8 * 1024 * 1024
        {
            return Err(Error::InvalidInput);
        }
        Ok(image)
    }
    pub fn add(
        &mut self,
        tree: &Conversation,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<(), &'static str> {
        self.prune(tree);
        if self.pending.len() >= 16 {
            return Err("每条消息最多 16 张图片 / Up to 16 images per message");
        }
        if name.trim().is_empty()
            || name.len() > 255
            || name
                .chars()
                .any(|c| c.is_control() || c == '/' || c == '\\')
        {
            return Err("文件名无效 / Invalid filename");
        }
        let kind = detect(&bytes).ok_or("不支持的图片格式 / Unsupported image format")?;
        let total: usize = self.blobs.values().map(|b| b.bytes.len()).sum();
        if total.saturating_add(bytes.len()) > MAX_BYTES {
            return Err("图片合计超过 10 MiB / Images exceed 10 MiB total");
        }
        let id = Uuid::new_v4();
        self.blobs.insert(
            id,
            Blob {
                name,
                media_type: kind,
                bytes: Arc::new(Zeroizing::new(bytes)),
            },
        );
        self.pending.push(id);
        Ok(())
    }
    /// Store a generated attachment without changing the user's pending draft.
    pub fn add_output(
        &mut self,
        tree: &Conversation,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<Content, &'static str> {
        self.prune(tree);
        if name.trim().is_empty()
            || name.len() > 255
            || name
                .chars()
                .any(|c| c.is_control() || c == '/' || c == '\\')
        {
            return Err("Invalid filename");
        }
        let kind = detect(&bytes).ok_or("Unsupported image")?;
        let total: usize = self.blobs.values().map(|b| b.bytes.len()).sum();
        if total.saturating_add(bytes.len()) > MAX_BYTES {
            return Err("Images exceed 10 MiB total");
        }
        let id = Uuid::new_v4();
        self.blobs.insert(
            id,
            Blob {
                name: name.clone(),
                media_type: kind,
                bytes: Arc::new(Zeroizing::new(bytes)),
            },
        );
        Ok(Content::Attachment {
            id,
            name,
            media_type: kind.into(),
        })
    }
    pub fn remove(&mut self, tree: &Conversation, id: Uuid) {
        self.pending.retain(|v| *v != id);
        self.prune(tree);
    }
    pub fn begin_edit(&mut self, tree: &Conversation, id: Uuid) -> Result<(), &'static str> {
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
            return Err("附件不可用 / Attachment unavailable");
        }
        self.saved = Some(std::mem::replace(&mut self.pending, ids));
        Ok(())
    }
    pub fn finish_edit(&mut self, tree: &Conversation) {
        self.pending = self.saved.take().unwrap_or_default();
        self.prune(tree);
    }
    pub fn finish_new(&mut self, tree: &Conversation) {
        self.pending.clear();
        self.prune(tree);
    }
    pub fn bundle(&self, tree: &Conversation) -> Result<chat_local::bundle::Bundle, String> {
        let mut bytes = BTreeMap::new();
        for (id, mime, name) in tree.attachments() {
            let blob = self.blobs.get(&id).ok_or("attachment unavailable")?;
            if blob.media_type != mime || blob.name != name {
                return Err("attachment metadata mismatch".into());
            }
            bytes.entry(id).or_insert_with(|| blob.bytes.to_vec());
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
            let data = bytes.remove(&id).ok_or("attachment unavailable")?;
            let kind = detect(&data).ok_or("unsupported image")?;
            if kind != mime {
                return Err("attachment type mismatch".into());
            }
            blobs.insert(
                id,
                Blob {
                    name: name.into(),
                    media_type: kind,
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
    fn prune(&mut self, tree: &Conversation) {
        let keep: BTreeSet<_> = tree
            .attachments()
            .map(|(id, _, _)| id)
            .chain(self.pending.iter().copied())
            .chain(self.saved.iter().flatten().copied())
            .collect();
        self.blobs.retain(|id, _| keep.contains(id));
    }
}
impl ImageResolver for Images {
    fn resolve(&self, id: Uuid) -> Result<Image, Error> {
        let b = self.blobs.get(&id).ok_or(Error::AttachmentUnavailable)?;
        Ok(Image {
            media_type: b.media_type.into(),
            bytes: b.bytes.to_vec(),
        })
    }
}
fn detect(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::{MemoryPolicy, Role};
    #[test]
    fn preview_accepts_valid_local_images_and_rejects_bad_headers() {
        let tree = Conversation::new("test");
        let mut images = Images::default();
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 3)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        images
            .add(&tree, "valid.png".into(), encoded.into_inner())
            .unwrap();
        let id = images.pending()[0].0;
        assert_eq!(images.preview(id).unwrap().media_type, "image/png");
        images
            .add(
                &tree,
                "bad.png".into(),
                b"\x89PNG\r\n\x1a\ninvalid".to_vec(),
            )
            .unwrap();
        assert!(images.preview(images.pending()[1].0).is_err());
        let mut oversized = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(4097, 1)
            .write_to(&mut oversized, image::ImageFormat::Png)
            .unwrap();
        images
            .add(&tree, "wide.png".into(), oversized.into_inner())
            .unwrap();
        assert!(images.preview(images.pending()[2].0).is_err());
        assert!(images.preview(Uuid::new_v4()).is_err());
    }
    #[test]
    fn preview_tracks_edit_and_draft_attachment_lifetimes() {
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let data = encoded.into_inner();
        let mut tree = Conversation::new("test");
        let mut images = Images::default();
        images
            .add(&tree, "history.png".into(), data.clone())
            .unwrap();
        let historical = images.pending()[0].0;
        let root = tree
            .append(
                None,
                Role::User,
                images.content(),
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        images.finish_new(&tree);
        images.add(&tree, "draft.png".into(), data).unwrap();
        let draft = images.pending()[0].0;
        images.begin_edit(&tree, root).unwrap();
        assert!(images.preview(historical).is_ok());
        images.remove(&tree, historical);
        images.finish_edit(&tree);
        assert_eq!(images.pending()[0].0, draft);
        assert!(images.preview(draft).is_ok());
        assert!(images.preview(historical).is_ok());
        images.remove(&tree, draft);
        assert!(images.preview(draft).is_err());
    }
    #[test]
    fn branch_edit_retains_images_and_restores_draft() {
        let mut tree = Conversation::new("test");
        let mut images = Images::default();
        images
            .add(&tree, "a.png".into(), b"\x89PNG\r\n\x1a\nabc".to_vec())
            .unwrap();
        let first = images.pending()[0].0;
        let id = tree
            .append(
                None,
                Role::User,
                images.content(),
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        images.finish_new(&tree);
        images
            .add(&tree, "draft.jpg".into(), b"\xff\xd8\xffabc".to_vec())
            .unwrap();
        let draft = images.pending()[0].0;
        images.begin_edit(&tree, id).unwrap();
        images.remove(&tree, first);
        images.finish_edit(&tree);
        assert_eq!(images.pending()[0].0, draft);
        assert!(images.resolve(first).is_ok());
        assert!(images.add(&tree, "bad".into(), vec![0]).is_err());
    }
    #[test]
    fn bounds_and_invalid_names_leave_existing_attachments_intact() {
        let tree = Conversation::new("test");
        let mut images = Images::default();
        for n in 0..16 {
            images
                .add(&tree, format!("{n}.png"), b"\x89PNG\r\n\x1a\n".to_vec())
                .unwrap();
        }
        assert!(
            images
                .add(&tree, "extra.png".into(), b"\x89PNG\r\n\x1a\n".to_vec())
                .is_err()
        );
        assert_eq!(images.pending().len(), 16);
        let mut other = Images::default();
        let mut oversized = vec![0; MAX_BYTES + 1];
        oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(other.add(&tree, "large.png".into(), oversized).is_err());
        assert!(
            other
                .add(&tree, "../bad.png".into(), b"\x89PNG\r\n\x1a\n".to_vec())
                .is_err()
        );
        assert!(other.pending().is_empty());
    }
    #[test]
    fn bundle_roundtrip_keeps_image_bytes_and_rejects_mismatched_mime() {
        let mut tree = Conversation::new("test");
        let mut images = Images::default();
        let data = b"\x89PNG\r\n\x1a\nexample".to_vec();
        images.add(&tree, "photo.png".into(), data.clone()).unwrap();
        let image_id = images.pending()[0].0;
        let root = tree
            .append(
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
        tree.append(
            Some(root),
            Role::Assistant,
            vec![Content::Text {
                text: "answer".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
        let encoded = images.bundle(&tree).unwrap().encode().unwrap();
        let (restored, restored_images) =
            Images::from_bundle(chat_local::bundle::Bundle::decode(&encoded).unwrap()).unwrap();
        assert_eq!(restored.to_json().unwrap(), tree.to_json().unwrap());
        assert_eq!(restored_images.resolve(image_id).unwrap().bytes, data);
        let mut wrong = BTreeMap::new();
        wrong.insert(image_id, b"\xff\xd8\xffbad".to_vec());
        let bad = chat_local::bundle::Bundle::new(tree, wrong).unwrap();
        assert!(Images::from_bundle(bad).is_err());
    }
}
