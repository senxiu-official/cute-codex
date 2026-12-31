use base64::Engine;
use codex_protocol::external_input::Image;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use sha2::Digest;
use sha2::Sha256;
use std::fs::File;
use std::io::Read;
use std::io::{self};
use std::path::Path;

fn unavailable() -> io::Error {
    io::Error::other("attachmentUnavailable")
}

#[cfg(unix)]
fn open_root(root: &Path) -> io::Result<File> {
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::open;
    use std::os::unix::fs::MetadataExt;
    let file = File::from(open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(file)
}

#[cfg(windows)]
fn open_root(root: &Path) -> io::Result<File> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::fs::OpenOptionsExt;
    let file = File::options()
        .read(true)
        .share_mode(3)
        .custom_flags(0x02000000 | 0x00200000)
        .open(root)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
        return Err(unavailable());
    }
    Ok(file)
}

pub fn external_image_root_available(root: &Path) -> bool {
    root.is_absolute()
        && !root
            .components()
            .any(|p| matches!(p, std::path::Component::ParentDir))
        && open_root(root).is_ok()
}

#[cfg(unix)]
fn open_child(directory: &File, _root: &Path, name: &str) -> io::Result<File> {
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::openat;
    Ok(File::from(openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?))
}

#[cfg(windows)]
fn open_child(_directory: &File, root: &Path, name: &str) -> io::Result<File> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::fs::OpenOptionsExt;
    let file = File::options()
        .read(true)
        .share_mode(1)
        .custom_flags(0x00200000)
        .open(root.join(name))?;
    if file.metadata()?.file_attributes() & 0x400 != 0 {
        return Err(unavailable());
    }
    Ok(file)
}

fn read_image(root: &Path, image: &Image) -> io::Result<Vec<u8>> {
    let ext = match image.mime.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return Err(unavailable()),
    };
    let name = format!("{}.{ext}", image.sha256);
    if root.join(&name).as_os_str() != Path::new(&image.local_path).as_os_str() {
        return Err(unavailable());
    }
    let directory = open_root(root)?;
    let file = open_child(&directory, root, &name)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != u64::from(image.size) {
        return Err(unavailable());
    }
    let mut bytes = Vec::with_capacity(image.size as usize);
    file.take(u64::from(image.size) + 1)
        .read_to_end(&mut bytes)?;
    let signature = match ext {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" => bytes.starts_with(b"\xff\xd8\xff"),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    };
    if !signature
        || bytes.len() != image.size as usize
        || format!("{:x}", Sha256::digest(&bytes)) != image.sha256
    {
        return Err(unavailable());
    }
    Ok(bytes)
}

pub(crate) fn verify(root: Option<&Path>, images: &[Image]) -> io::Result<()> {
    for image in images {
        read_image(root.ok_or_else(unavailable)?, image).map_err(|_| unavailable())?;
    }
    Ok(())
}

pub(crate) fn mark_unavailable(item: &mut ResponseItem, images: &[Image]) {
    if let ResponseItem::FunctionCallOutput { output, .. } = item {
        let mut text = output.text_content().unwrap_or_default().to_owned();
        for image in images {
            text.push_str(&format!("\n附件：{}（附件不可用，attachmentUnavailable）", image.attachment_ref));
        }
        *output = FunctionCallOutputPayload::from_text(text);
    }
}

pub(crate) fn project(
    root: Option<&Path>,
    images: &[Image],
    item: &mut ResponseItem,
    supports_images: bool,
) -> io::Result<()> {
    let ResponseItem::FunctionCallOutput { output, .. } = item else {
        return Err(unavailable());
    };
    let mut text = output.text_content().ok_or_else(unavailable)?.to_owned();
    if !supports_images {
        for image in images {
            text.push_str(&format!(
                "\n附件：{}（此模型无法看图）",
                image.attachment_ref
            ));
        }
        *output = FunctionCallOutputPayload::from_text(text);
        return Ok(());
    }
    let mut parts = vec![FunctionCallOutputContentItem::InputText { text }];
    for image in images {
        let bytes = read_image(root.ok_or_else(unavailable)?, image).map_err(|_| unavailable())?;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        parts.push(FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: format!("data:{};base64,{data}", image.mime),
            },
            detail: None,
        });
    }
    *output = FunctionCallOutputPayload::from_content_items(parts);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::external_input::ImageOrigin;

    #[test]
    fn verified_images_are_ordered_parts_of_one_external_event() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut images = Vec::new();
        for bytes in [b"GIF89a-one", b"GIF89a-two"] {
            let sha256 = format!("{:x}", Sha256::digest(bytes));
            let path = dir.path().join(format!("{sha256}.gif"));
            std::fs::write(&path, bytes).unwrap();
            images.push(Image {
                attachment_ref: format!("cutex:attachment/{}", uuid::Uuid::new_v4()),
                mime: "image/gif".into(),
                size: bytes.len() as u32,
                sha256,
                local_path: path.to_str().unwrap().into(),
                origin: ImageOrigin {
                    kind: "owner".into(),
                    session_id: "cutex.source".into(),
                    message_id: "original".into(),
                },
            });
        }
        let original = ResponseItem::FunctionCallOutput {
            id: None,
            call_id: None,
            name: Some("external_event".into()),
            namespace: Some("external".into()),
            output: FunctionCallOutputPayload::from_text("agent text".into()),
            internal_chat_message_metadata_passthrough: None,
        };
        let mut item = original.clone();
        project(Some(dir.path()), &images, &mut item, true).unwrap();
        let ResponseItem::FunctionCallOutput { output, .. } = item else {
            panic!()
        };
        let parts = output.content_items().unwrap();
        assert_eq!(parts.len(), 3);
        for (part, data) in parts[1..].iter().zip([b"GIF89a-one", b"GIF89a-two"]) {
            let FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline { image_url },
                ..
            } = part
            else {
                panic!()
            };
            assert_eq!(
                *image_url,
                format!(
                    "data:image/gif;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(data)
                )
            );
        }
        let mut text_only = original;
        project(None, &images, &mut text_only, false).unwrap();
        let ResponseItem::FunctionCallOutput { output, .. } = text_only else {
            panic!()
        };
        assert_eq!(
            output
                .text_content()
                .unwrap()
                .matches("此模型无法看图")
                .count(),
            2
        );
        std::fs::write(&images[0].local_path, b"GIF89a-bad").unwrap();
        assert!(verify(Some(dir.path()), &images).is_err());
    }
}
