use crate::blob::AudioBuffer;
use crate::storage::AudioStorage;
use crate::storage::backend::ByteStream;
use crate::streamingpath::normalize::{SafeCharsType, normalize};
use async_trait::async_trait;
use color_eyre::Result;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio_util::io::ReaderStream;

#[derive(Debug, Clone)]
pub struct FileStorage {
    pub base_dir: PathBuf,
    pub path_prefix: String,
    pub safe_chars: SafeCharsType,
}

#[async_trait]
impl AudioStorage for FileStorage {
    async fn get(&self, key: &str) -> Result<AudioBuffer> {
        let storage = self.clone();
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let (root, key) = storage.confined_path(&key)?;
            let mut bytes = Vec::new();
            root.open(key)?.read_to_end(&mut bytes)?;
            Ok(AudioBuffer::from_bytes(bytes))
        })
        .await?
    }

    async fn put(&self, key: &str, blob: &AudioBuffer) -> Result<()> {
        let storage = self.clone();
        let key = key.to_owned();
        let bytes = blob.clone().into_bytes();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let (root, key) = storage.confined_path(&key)?;
            let parent = key.parent().unwrap_or(Path::new(""));
            root.create_dir_all(parent)?;
            let temp = parent.join(format!(".{}.tmp", rand::random::<u128>()));
            let result = (|| -> Result<()> {
                let mut options = cap_std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                let mut file = root.open_with(&temp, &options)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                root.rename(&temp, &root, &key)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = root.remove_file(&temp);
            }
            result
        })
        .await?
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let storage = self.clone();
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || {
            let (root, key) = storage.confined_path(&key)?;
            root.remove_file(key)?;
            Ok(())
        })
        .await?
    }

    async fn get_stream(&self, key: &str) -> Result<ByteStream> {
        let storage = self.clone();
        let key = key.to_owned();
        let file = tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
            let (root, key) = storage.confined_path(&key)?;
            Ok(root.open(key)?.into_std())
        })
        .await??;
        let stream = ReaderStream::new(File::from_std(file));
        Ok(Box::pin(futures::stream::StreamExt::map(stream, |r| {
            r.map_err(|e| e.into())
        })))
    }

    async fn list(&self) -> Result<Vec<String>> {
        let storage = self.clone();
        tokio::task::spawn_blocking(move || {
            let (root, _) = storage.confined_path("list-placeholder")?;
            let mut keys = Vec::new();
            for entry in root.entries()? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && let Some(name) = entry.file_name().to_str()
                {
                    keys.push(name.to_owned());
                }
            }
            keys.sort();
            Ok(keys)
        })
        .await?
    }
}

impl FileStorage {
    /// Resolve every operation relative to an OS-backed directory capability.
    /// cap-std confines symlink resolution too, avoiding canonicalize/open races.
    fn confined_path(&self, key: &str) -> Result<(cap_std::fs::Dir, PathBuf)> {
        use std::path::Component;
        let safe_key = normalize(key, &self.safe_chars);
        for value in [key, safe_key.as_str(), self.path_prefix.as_str()] {
            color_eyre::eyre::ensure!(
                !value.contains('\\')
                    && !value.contains('\0')
                    && Path::new(value)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                "Storage keys must be relative paths without traversal"
            );
        }
        color_eyre::eyre::ensure!(!key.is_empty(), "Empty storage key");
        std::fs::create_dir_all(&self.base_dir)?;
        let base =
            cap_std::fs::Dir::open_ambient_dir(&self.base_dir, cap_std::ambient_authority())?;
        if !self.path_prefix.is_empty() {
            base.create_dir_all(&self.path_prefix)?;
        }
        let root = if self.path_prefix.is_empty() {
            base
        } else {
            base.open_dir(&self.path_prefix)?
        };
        Ok((root, PathBuf::from(safe_key)))
    }

    pub fn new(base_dir: PathBuf, path_prefix: String, safe_chars: SafeCharsType) -> Self {
        FileStorage {
            base_dir,
            path_prefix,
            safe_chars,
        }
    }

    pub fn get_full_path(&self, key: &str) -> PathBuf {
        let safe_key = normalize(key, &self.safe_chars);
        self.base_dir
            .join(Path::new(&self.path_prefix))
            .join(safe_key)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob::AudioFormat;
    use tempfile::tempdir;
    use tokio::fs as tokio_fs;

    // Helper function to create a test audio buffer
    fn create_test_audio_buffer(data: &[u8]) -> AudioBuffer {
        // Use the public constructor method instead of directly accessing private fields
        // This avoids the "field is private" errors
        AudioBuffer::from_bytes_with_format(data.to_vec(), AudioFormat::Mp3)
    }

    #[tokio::test]
    async fn test_new_storage() {
        let base_dir = PathBuf::from("/tmp");
        let path_prefix = "audio_files".to_string();
        let safe_chars = SafeCharsType::Default;

        let storage = FileStorage::new(base_dir.clone(), path_prefix.clone(), safe_chars);

        assert_eq!(storage.base_dir, base_dir);
        assert_eq!(storage.path_prefix, path_prefix);
        assert_eq!(storage.safe_chars, SafeCharsType::Default);
    }

    #[tokio::test]
    async fn test_get_full_path() {
        let base_dir = PathBuf::from("/tmp");
        let path_prefix = "audio_files".to_string();
        let storage = FileStorage::new(
            base_dir.clone(),
            path_prefix.clone(),
            SafeCharsType::Default,
        );

        let key = "test/my-audio.mp3";
        let full_path = storage.get_full_path(key);

        assert_eq!(
            full_path,
            PathBuf::from("/tmp/audio_files/test/my-audio.mp3")
        );
    }

    #[tokio::test]
    async fn test_get_full_path_with_special_chars() {
        let base_dir = PathBuf::from("/tmp");
        let path_prefix = "audio_files".to_string();
        let storage = FileStorage::new(
            base_dir.clone(),
            path_prefix.clone(),
            SafeCharsType::Default,
        );

        let key = "test/my audio!@#.mp3";
        let full_path = storage.get_full_path(key);

        // Special characters should be normalized
        assert_ne!(
            full_path,
            PathBuf::from("/tmp/audio_files/test/my audio!@#.mp3")
        );
    }

    #[tokio::test]
    async fn test_put_and_get() -> Result<()> {
        let temp_dir = tempdir()?;
        let base_dir = temp_dir.path().to_path_buf();
        let path_prefix = "audio_files".to_string();
        let storage = FileStorage::new(base_dir, path_prefix, SafeCharsType::Default);

        // Create test data
        let test_data = b"This is test audio data";
        let audio_buffer = create_test_audio_buffer(test_data);
        let key = "test/my-audio.mp3";

        // Put the audio
        storage.put(key, &audio_buffer).await?;

        // Get the audio
        let retrieved_buffer = storage.get(key).await?;

        // Verify the content
        assert_eq!(retrieved_buffer.as_ref(), test_data);

        Ok(())
    }

    #[tokio::test]
    async fn test_put_and_delete() -> Result<()> {
        let temp_dir = tempdir()?;
        let base_dir = temp_dir.path().to_path_buf();
        let path_prefix = "audio_files".to_string();
        let storage = FileStorage::new(base_dir, path_prefix, SafeCharsType::Default);

        // Create test data
        let test_data = b"This is test audio data";
        let audio_buffer = create_test_audio_buffer(test_data);
        let key = "test/my-audio.mp3";

        // Put the audio
        storage.put(key, &audio_buffer).await?;

        // Verify file exists
        let full_path = storage.get_full_path(key);
        assert!(tokio_fs::try_exists(&full_path).await?);

        // Delete the file
        storage.delete(key).await?;

        // Verify file doesn't exist anymore
        assert!(!tokio_fs::try_exists(&full_path).await?);

        Ok(())
    }

    #[tokio::test]
    async fn test_get_nonexistent_file() {
        let temp_dir = tempdir().unwrap();
        let base_dir = temp_dir.path().to_path_buf();
        let path_prefix = "audio_files".to_string();
        let storage = FileStorage::new(base_dir, path_prefix, SafeCharsType::Default);

        let key = "nonexistent/audio.mp3";
        let result = storage.get(key).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_delete_nonexistent_file() {
        let temp_dir = tempdir().unwrap();
        let base_dir = temp_dir.path().to_path_buf();
        let path_prefix = "audio_files".to_string();
        let storage = FileStorage::new(base_dir, path_prefix, SafeCharsType::Default);

        let key = "nonexistent/audio.mp3";
        let result = storage.delete(key).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_put_with_nested_directories() -> Result<()> {
        let temp_dir = tempdir()?;
        let base_dir = temp_dir.path().to_path_buf();
        let path_prefix = "audio_files".to_string();
        let storage = FileStorage::new(base_dir.clone(), path_prefix, SafeCharsType::Default);

        // Create test data with deeply nested path
        let test_data = b"This is test audio data";
        let audio_buffer = create_test_audio_buffer(test_data);
        let key = "deep/nested/path/structure/audio.mp3";

        // Put the audio
        storage.put(key, &audio_buffer).await?;

        // Verify full directory structure was created
        let expected_dir = base_dir.join("audio_files/deep/nested/path/structure");
        assert!(tokio_fs::try_exists(&expected_dir).await?);

        // Verify file exists
        let full_path = storage.get_full_path(key);
        assert!(tokio_fs::try_exists(&full_path).await?);

        Ok(())
    }

    #[tokio::test]
    async fn test_different_safe_chars_types() -> Result<()> {
        let temp_dir = tempdir()?;
        let base_dir = temp_dir.path().to_path_buf();
        let path_prefix = "audio_files".to_string();

        // Create storage with different SafeCharsType
        let strict_storage = FileStorage::new(
            base_dir.clone(),
            path_prefix.clone(),
            SafeCharsType::Default,
        );

        let relaxed_storage =
            FileStorage::new(base_dir.clone(), path_prefix.clone(), SafeCharsType::Noop);

        let key_with_spaces = "test/my audio file.mp3";

        // Get paths with different normalization
        let strict_path = strict_storage.get_full_path(key_with_spaces);
        let relaxed_path = relaxed_storage.get_full_path(key_with_spaces);

        // Paths should be different due to different normalization
        assert_ne!(strict_path, relaxed_path);

        Ok(())
    }
}
