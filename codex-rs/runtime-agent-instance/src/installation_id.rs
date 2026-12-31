use std::fs::OpenOptions;
use std::io::Read;
use std::io::Result;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use codex_utils_absolute_path::AbsolutePathBuf;
use tokio::fs;
use uuid::Uuid;

const INSTALLATION_ID_FILENAME: &str = "installation_id";

pub async fn resolve_installation_id(codex_home: &AbsolutePathBuf) -> Result<String> {
    // One source of truth for HTTP, WebSocket, runtime auth and analytics.
    // Fail closed if a selected profile cannot open its own file.
    if codex_login::profile_installation_enabled() {
        return tokio::task::spawn_blocking(|| {
            resolve_locked(codex_login::open_profile_installation_id()?)
        })
        .await?;
    }
    let path = codex_home.join(INSTALLATION_ID_FILENAME);
    fs::create_dir_all(codex_home).await?;
    tokio::task::spawn_blocking(move || {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);

        #[cfg(unix)]
        {
            options.mode(0o644);
        }

        let file = options.open(&path)?;
        #[cfg(unix)]
        {
            let metadata = file.metadata()?;
            if metadata.permissions().mode() & 0o777 != 0o644 {
                let mut permissions = metadata.permissions();
                permissions.set_mode(0o644);
                file.set_permissions(permissions)?;
            }
        }
        resolve_locked(file)
    })
    .await?
}

fn resolve_locked(mut file: std::fs::File) -> Result<String> {
    file.lock_shared()?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    if Uuid::parse_str(contents.trim()).is_err() {
        // Another process can initialize the ID while we switch locks. Read it again
        // under the exclusive lock before deciding whether to create a new one.
        file.unlock()?;
        file.lock()?;
        file.seek(SeekFrom::Start(0))?;
        contents.clear();
        file.read_to_string(&mut contents)?;
    }

    let trimmed = contents.trim();
    if !trimmed.is_empty()
        && let Ok(existing) = Uuid::parse_str(trimmed)
    {
        return Ok(existing.to_string());
    }

    let installation_id = Uuid::new_v4().to_string();
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(installation_id.as_bytes())?;
    file.flush()?;
    file.sync_all()?;

    Ok(installation_id)
}

#[cfg(test)]
mod tests {
    use super::INSTALLATION_ID_FILENAME;
    use super::resolve_installation_id;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use uuid::Uuid;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn concurrent_first_use_and_reopen_share_only_the_selected_file() {
        let root = TempDir::new().unwrap();
        let resolve = |profile: &str| {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(root.path().join(profile))
                .unwrap();
            super::resolve_locked(file).unwrap()
        };
        std::thread::scope(|scope| {
            let tasks = (0..8)
                .map(|_| scope.spawn(|| resolve("A")))
                .collect::<Vec<_>>();
            let ids = tasks
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>();
            assert!(ids.iter().all(|id| *id == ids[0]));
            assert_eq!(Uuid::parse_str(&ids[0]).unwrap().get_version_num(), 4);
            assert_eq!(resolve("A"), ids[0]);
            assert_ne!(resolve("B"), ids[0]);
        });
    }

    #[tokio::test]
    async fn resolve_installation_id_generates_and_persists_uuid() {
        let codex_home = TempDir::new().expect("create temp dir");
        let codex_home_abs = AbsolutePathBuf::from_absolute_path(codex_home.path())
            .expect("absolute temporary directory");
        let persisted_path = codex_home.path().join(INSTALLATION_ID_FILENAME);

        let installation_id = resolve_installation_id(&codex_home_abs)
            .await
            .expect("resolve installation id");

        assert_eq!(
            std::fs::read_to_string(&persisted_path).expect("read persisted installation id"),
            installation_id
        );
        assert!(Uuid::parse_str(&installation_id).is_ok());

        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&persisted_path)
                .expect("read installation id metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o644);
        }
    }

    #[tokio::test]
    async fn resolve_installation_id_reuses_existing_uuid() {
        let codex_home = TempDir::new().expect("create temp dir");
        let codex_home_abs = AbsolutePathBuf::from_absolute_path(codex_home.path())
            .expect("absolute temporary directory");
        let existing = Uuid::new_v4().to_string().to_uppercase();
        std::fs::write(
            codex_home.path().join(INSTALLATION_ID_FILENAME),
            existing.clone(),
        )
        .expect("write installation id");

        #[cfg(unix)]
        let reader = {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(codex_home.path().join(INSTALLATION_ID_FILENAME))
                .expect("open existing ID");
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .expect("set existing permissions");
            file.lock_shared().expect("share existing ID");
            file
        };
        let resolved = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            resolve_installation_id(&codex_home_abs),
        )
        .await
        .expect("valid ID readers must not serialize")
        .expect("resolve installation id");

        assert_eq!(
            resolved,
            Uuid::parse_str(existing.as_str())
                .expect("parse existing installation id")
                .to_string()
        );
        #[cfg(unix)]
        assert_eq!(
            reader
                .metadata()
                .expect("read installation id metadata")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[tokio::test]
    async fn resolve_installation_id_rewrites_invalid_file_contents() {
        let codex_home = TempDir::new().expect("create temp dir");
        let codex_home_abs = AbsolutePathBuf::from_absolute_path(codex_home.path())
            .expect("absolute temporary directory");
        std::fs::write(
            codex_home.path().join(INSTALLATION_ID_FILENAME),
            "not-a-uuid",
        )
        .expect("write invalid installation id");

        let resolved = resolve_installation_id(&codex_home_abs)
            .await
            .expect("resolve installation id");

        assert!(Uuid::parse_str(&resolved).is_ok());
        assert_eq!(
            std::fs::read_to_string(codex_home.path().join(INSTALLATION_ID_FILENAME))
                .expect("read rewritten installation id"),
            resolved
        );
    }
}
