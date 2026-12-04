//! Explicit transfer files shared with the Web client.
use chat_core::conversation::MAX_IMPORT_BYTES;
use chat_local::bundle::Bundle;
use std::{io::Write, path::Path};
use zeroize::Zeroizing;

pub(crate) fn read(path: &Path) -> Result<Bundle, String> {
    let (_, bytes) = crate::tool_file::read_file(path, MAX_IMPORT_BYTES)?;
    Bundle::decode(&Zeroizing::new(bytes))
}

pub(crate) fn write_new(path: &Path, bundle: &Bundle) -> Result<(), String> {
    let bytes = bundle.encode()?;
    write_bytes_new(path, &bytes)
}

pub(crate) fn read_encrypted(path: &Path, passphrase: &str) -> Result<Bundle, String> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or("invalid filename")?;
    let id = name
        .strip_suffix(".bundle")
        .or_else(|| name.strip_suffix(".archive"))
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .ok_or("invalid snapshot filename")?;
    let (_, bytes) =
        crate::tool_file::read_file(path, chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES)?;
    chat_local::archive::decrypt_conversation_bundle(id, &bytes, passphrase)
}

pub(crate) fn write_encrypted(path: &Path, id: uuid::Uuid, bytes: &[u8]) -> Result<(), String> {
    if path.file_name().and_then(|v| v.to_str()) != Some(format!("{id}.bundle").as_str()) {
        return Err("文件名必须保留快照 ID / Filename must retain the snapshot ID".into());
    }
    if bytes.len() > chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES {
        return Err("文件过大 / File too large".into());
    }
    write_bytes_new(path, bytes)
}

pub(crate) fn write_bytes_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(|_| "无法创建文件 / Could not create file")?;
    temporary
        .write_all(bytes)
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(|_| "无法写入文件 / Could not write file")?;
    temporary
        .persist_noclobber(path)
        .map_err(|_| "文件已存在或无法保存 / File exists or cannot be saved")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::Conversation;
    #[test]
    fn raw_export_refuses_to_overwrite_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        write_bytes_new(&path, b"first").unwrap();
        assert!(write_bytes_new(&path, b"second").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"first");
    }
    #[test]
    fn transfer_roundtrip_and_existing_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.chat");
        let bundle = Bundle::new(Conversation::new("fixture"), Default::default()).unwrap();
        write_new(&path, &bundle).unwrap();
        assert_eq!(read(&path).unwrap().conversation().title, "fixture");
        let previous = std::fs::read(&path).unwrap();
        assert!(write_new(&path, &bundle).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), previous);
        assert!(read(&dir.path().join("missing")).is_err());
    }
    #[test]
    fn imported_bundle_restores_images_and_clears_external_permissions() {
        use crate::{Chat, Message, StorageChoice, update};
        use chat_core::conversation::{Content, MemoryPolicy, Role};
        let mut original = Chat::default();
        let image = original
            .images
            .add(
                &original.conversation,
                "test.png".into(),
                b"\x89PNG\r\n\x1a\nexample".to_vec(),
            )
            .unwrap();
        let id = original
            .conversation
            .append(
                None,
                Role::User,
                original.images.content(),
                MemoryPolicy {
                    read: true,
                    write: true,
                },
            )
            .unwrap();
        original.images.finish_new(&original.conversation);
        let bundle = original.images.make_bundle(&original.conversation).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cross-platform.chat");
        write_new(&path, &bundle).unwrap();
        let mut imported = Chat {
            pending: true,
            ..Chat::default()
        };
        let _ = update(
            &mut imported,
            Message::BundleImported(Ok(read(&path).unwrap())),
        );
        assert_eq!(imported.storage, StorageChoice::Temporary);
        let message = imported.conversation.get(id).unwrap();
        assert!(!message.memory.read && !message.memory.write);
        assert!(
            message
                .content
                .iter()
                .any(|part| matches!(part, Content::Attachment { id, .. } if *id == image))
        );
        assert_eq!(
            chat_providers::ImageResolver::resolve(&imported.images, image)
                .unwrap()
                .bytes,
            b"\x89PNG\r\n\x1a\nexample"
        );
        let before = imported.conversation.to_json().unwrap();
        imported.pending = true;
        let _ = update(
            &mut imported,
            Message::BundleImported(Err("bad file".into())),
        );
        assert_eq!(imported.conversation.to_json().unwrap(), before);
        assert!(!imported.pending);
    }
    #[test]
    fn encrypted_transfer_preserves_authenticated_id_and_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let bundle =
            Bundle::new(Conversation::new("encrypted fixture"), Default::default()).unwrap();
        let password = "A unique long passphrase 437!";
        let (id, encrypted) = chat_local::archive::encrypt_bundle(&bundle, password).unwrap();
        let path = dir.path().join(format!("{id}.bundle"));
        assert!(write_encrypted(&dir.path().join("renamed.bundle"), id, &encrypted).is_err());
        write_encrypted(&path, id, &encrypted).unwrap();
        assert!(write_encrypted(&path, id, &encrypted).is_err());
        assert_eq!(
            read_encrypted(&path, password)
                .unwrap()
                .conversation()
                .title,
            "encrypted fixture"
        );
        assert!(read_encrypted(&path, "incorrect passphrase 125!").is_err());
        let wrong_id_path = dir.path().join(format!("{}.bundle", uuid::Uuid::new_v4()));
        std::fs::copy(&path, &wrong_id_path).unwrap();
        assert!(read_encrypted(&wrong_id_path, password).is_err());
    }
    #[test]
    fn imports_legacy_text_archive_from_selected_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        let store = chat_local::archive::ArchiveStore::new(&path);
        let password = "A unique long passphrase 437!";
        let id = store
            .save(
                chat_core::Storage::Local,
                &Conversation::new("legacy"),
                password,
            )
            .unwrap();
        let imported = read_encrypted(&path.join(format!("{id}.archive")), password).unwrap();
        assert_eq!(imported.conversation().title, "legacy");
        assert!(imported.conversation().attachments().next().is_none());
    }
}
