//! Select the native Windows file credential store independently of CODEX_HOME.
//! Keep the chosen directory open without delete sharing for the owner's lifetime.
use super::*;
use crate::auth::storage::FileAuthStorage;
use std::fs::File;
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;

#[derive(Debug)]
pub(super) struct SelectedFile {
    storage: FileAuthStorage,
    _directory: File,
}

impl SelectedFile {
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() || path.file_name().is_none_or(|name| name != "auth.json") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows --auth-file requires an absolute auth.json path",
            ));
        }
        let parent = path
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .canonicalize()?;
        // FILE_FLAG_BACKUP_SEMANTICS opens directories. Read access, rather
        // than metadata-only access, enforces the omitted FILE_SHARE_DELETE.
        let directory = OpenOptions::new()
            .read(true)
            .share_mode(/*share_mode*/ 3)
            .custom_flags(/*flags*/ 0x0200_0000)
            .open(&parent)?;
        Ok(Self {
            storage: FileAuthStorage::new(parent),
            _directory: directory,
        })
    }
}

impl AuthStorageBackend for SelectedFile {
    fn load(&self) -> io::Result<Option<AuthDotJson>> {
        self.storage.load()
    }

    fn save(&self, auth: &AuthDotJson) -> io::Result<()> {
        self.storage.save(auth)
    }

    fn delete(&self) -> io::Result<bool> {
        self.storage.delete()
    }

    fn open_refresh_lock(&self) -> Option<io::Result<File>> {
        self.storage.open_refresh_lock()
    }

    fn open_installation_id(&self) -> io::Result<File> {
        let parent = self
            .storage
            .persistent_home()
            .ok_or(io::ErrorKind::NotFound)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(/*share_mode*/ 3)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(parent.join("installation_id"))?;
        // SAFETY: the handle is live and the output structure contains only integers.
        let mut info = unsafe { std::mem::zeroed() };
        // SAFETY: file and info both outlive this call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.nNumberOfLinks != 1 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installation_id_is_adjacent_and_rejects_shared_files() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let store = SelectedFile::open(home.path().join("auth.json"))?;
        drop(store.open_installation_id()?);
        let id = home.path().join("installation_id");
        std::fs::hard_link(&id, home.path().join("other"))?;
        assert_eq!(
            store.open_installation_id().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        Ok(())
    }

    #[test]
    fn selected_store_round_trip_and_delete_preserve_other_home() -> io::Result<()> {
        let selected = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let other_auth = other.path().join("auth.json");
        std::fs::write(&other_auth, b"unchanged")?;
        let store = SelectedFile::open(selected.path().join("auth.json"))?;
        assert!(store.load()?.is_none());
        let auth: AuthDotJson = serde_json::from_value(serde_json::json!({
            "OPENAI_API_KEY": "test-only-selected-key"
        }))?;
        store.save(&auth)?;
        assert_eq!(
            serde_json::to_value(store.load()?)?,
            serde_json::to_value(Some(auth))?
        );
        assert!(store.delete()?);
        assert!(store.load()?.is_none());
        assert_eq!(std::fs::read(other_auth)?, b"unchanged");
        Ok(())
    }

    #[test]
    fn selected_directory_cannot_be_replaced_while_in_use() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path().join("profile");
        std::fs::create_dir(&parent)?;
        let store = SelectedFile::open(parent.join("auth.json"))?;
        let renamed = root.path().join("replaced");
        assert!(std::fs::rename(&parent, &renamed).is_err());
        drop(store);
        std::fs::rename(parent, renamed)?;
        Ok(())
    }
}
