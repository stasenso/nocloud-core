use std::{io, path::{Component, Path, PathBuf}};

use tokio::{fs::{self, File, OpenOptions}, io::AsyncWriteExt};

use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StoragePathError {
    #[error("Путь файла пуст")]
    EmptyPath,
    #[error("Недопустимый компонент пути файла")]
    InvalidComponent,
    #[error("Путь файла выходит за лексические границы хранилища")]
    OutsideRoot,
}

#[derive(Clone)]
pub struct Storage {
    root: PathBuf,
}

impl Storage {
    // Только сохраняем выбранный каталог, без обращения к файловой системе.
    // Относительный путь отсчитывается от рабочего каталога процесса.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Проверяет имя лексически и собирает путь относительно выбранного корня.
    /// Не обращается к ФС и не защищает от symlink/reparse point и TOCTOU.
    /// Политика: существующее не перезаписывать. Атомарное обеспечение этой
    /// политики при публикации итогового файла относится к будущим шагам.
    pub fn resolve_upload_path(&self, name: &str) -> Result<PathBuf, StoragePathError> {
        if name.is_empty() {
            return Err(StoragePathError::EmptyPath);
        }

        let mut relative = PathBuf::new();
        // Одинаковые правила на всех ОС: нельзя полагаться только на Path::components,
        // который на Unix не распознаёт Windows-префиксы и обратный разделитель.
        for part in name.split(['/', '\\']) {
            if part.is_empty()
                || part == "."
                || part == ".."
                || part.ends_with(['.', ' '])
                || part.chars().any(|c| c.is_control() || "<>:\"|?*".contains(c))
                || is_windows_device_name(part)
            {
                return Err(StoragePathError::InvalidComponent);
            }
            // Защита от особой трактовки компонента целевой платформой.
            let mut components = Path::new(part).components();
            if !matches!(components.next(), Some(Component::Normal(_)))
                || components.next().is_some()
            {
                return Err(StoragePathError::InvalidComponent);
            }
            relative.push(part);
        }

        let path = self.root.join(relative);
        // Это проверка компонентов пути, а не строкового префикса и не реальной ФС.
        if !path.starts_with(&self.root) || path == self.root {
            return Err(StoragePathError::OutsideRoot);
        }
        Ok(path)
    }

    /// Принимает только итоговый путь, полученный через resolve_upload_path().
    /// Создаёт родительские каталоги и отдельный временный файл без перезаписи.
    /// Каталоги должны быть доверенными: symlink/reparse point и TOCTOU
    /// здесь не предотвращаются, лексическая проверка не изолирует реальную ФС.
    pub async fn create_upload_temp(&self, path: &Path, request_id: u32) -> io::Result<(File, PathBuf)> {
        let mut name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Нет имени для временного файла")
        })?.to_os_string();
        name.push(format!(".nocloud-part-{request_id}"));
        let temp_path = path.with_file_name(name);
        if let Some(parent) = temp_path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            fs::create_dir_all(parent).await?;
        }
        // request_id не уникален между соединениями. Конфликт возвращаем как
        // ошибку ФС; существующий файл не открываем и не усекаем.
        // Суффикс может превысить лимит имени/пути ФС — ошибку возвращаем без замены.
        let file = OpenOptions::new().write(true).create_new(true).open(&temp_path).await?;
        Ok((file, temp_path))
    }

    pub async fn write_upload_chunk(&self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes).await?;
        // Tokio может завершить write_all до окончания фоновой записи.
        // Ждём её и получаем ошибку до чтения следующей порции. Это не sync_all:
        // устойчивость на диске и публикация относятся к завершению загрузки.
        file.flush().await
    }

    /// Закрывает и удаляет временный файл незавершённой загрузки.
    /// Принимает путь из create_upload_temp(); каталоги не удаляются.
    /// Удаление по пути не защищает от symlink/reparse point и TOCTOU.
    pub async fn remove_upload_temp(&self, file: File, path: &Path) -> io::Result<()> {
        // into_std().await дожидается фоновых операций Tokio, drop закрывает
        // дескриптор до удаления (на Windows открытый файл удалить нельзя).
        drop(file.into_std().await);
        self.remove_upload_temp_path(path).await
    }

    /// Сбрасывает содержимое на диск и закрывает временный файл.
    /// При ошибке sync_all дескриптор закрывается при выходе из функции.
    pub async fn sync_and_close_upload_temp(&self, file: File) -> io::Result<()> {
        // write_upload_chunk уже выполнил flush; sync_all дополнительно
        // требует записи данных и метаданных на устройство.
        file.sync_all().await?;
        // into_std().await дожидается фоновых операций Tokio, drop закрывает
        // дескриптор до публикации (важно на Windows).
        drop(file.into_std().await);
        Ok(())
    }

    /// Публикует полный временный файл под итоговым именем без замены.
    /// Использует hard_link вместо rename: стандартный rename заменяет
    /// существующий файл на всех ОС. hard_link атомарно создаёт итоговое имя
    /// и возвращает AlreadyExists, если имя уже занято. Временный и итоговый
    /// файлы должны быть на одной ФС (они находятся в одном каталоге); ФС без
    /// жёстких ссылок вернёт ошибку. Защита от symlink/reparse point и TOCTOU
    /// в родительских каталогах не добавляется: каталоги должны быть доверенными.
    pub async fn publish_upload_temp(&self, temp_path: &Path, final_path: &Path) -> io::Result<()> {
        fs::hard_link(temp_path, final_path).await
    }

    /// Удаляет временное имя после публикации или после закрытия дескриптора
    /// при ошибке завершения. Каталоги не удаляются; защита от подмены пути
    /// по symlink/reparse point и TOCTOU не добавляется.
    pub async fn remove_upload_temp_path(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path).await
    }
}

fn is_windows_device_name(part: &str) -> bool {
    // Расширение не отменяет имя устройства; пробелы перед точкой также запрещаем.
    let stem = part.split('.').next().unwrap_or_default().trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) struct TestDirectory(pub PathBuf);

    impl TestDirectory {
        pub(crate) fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            loop {
                let path = std::env::temp_dir().join(format!("nocloud-test-{}-{}",
                    std::process::id(), NEXT_ID.fetch_add(1, Ordering::Relaxed)));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("Не удалось создать каталог теста: {error}"),
                }
            }
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("Не удалось удалить каталог теста");
        }
    }

    #[tokio::test]
    async fn write_upload_chunk_returns_write_error() {
        let dir = TestDirectory::new();
        let storage = Storage::new(&dir.0);
        let path = dir.0.join("read-only-handle");
        fs::write(&path, b"keep").await.unwrap();
        let mut file = File::open(&path).await.unwrap();
        assert!(storage.write_upload_chunk(&mut file, b"replace").await.is_err());
        drop(file);
        assert_eq!(fs::read(path).await.unwrap(), b"keep");
    }

    #[tokio::test]
    async fn remove_upload_temp_closes_and_deletes_partial_file() {
        let dir = TestDirectory::new();
        let storage = Storage::new(dir.0.join("storage"));
        let path = storage.resolve_upload_path("nested/a").unwrap();
        let (mut file, temp_path) = storage.create_upload_temp(&path, 1).await.unwrap();
        storage.write_upload_chunk(&mut file, b"partial").await.unwrap();
        storage.remove_upload_temp(file, &temp_path).await.unwrap();
        assert!(!temp_path.exists());
        assert!(!path.exists());
        assert!(storage.root().exists());
    }

    #[tokio::test]
    async fn publish_upload_temp_links_without_overwriting_then_cleanup() {
        let dir = TestDirectory::new();
        let storage = Storage::new(dir.0.join("storage"));
        let path = storage.resolve_upload_path("nested/a").unwrap();
        let (mut file, temp_path) = storage.create_upload_temp(&path, 1).await.unwrap();
        storage.write_upload_chunk(&mut file, b"content").await.unwrap();
        storage.sync_and_close_upload_temp(file).await.unwrap();
        storage.publish_upload_temp(&temp_path, &path).await.unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"content");
        assert_eq!(fs::read(&temp_path).await.unwrap(), b"content");
        storage.remove_upload_temp_path(&temp_path).await.unwrap();
        assert!(!temp_path.exists());
        assert_eq!(fs::read(&path).await.unwrap(), b"content");
    }

    #[tokio::test]
    async fn publish_upload_temp_rejects_existing_final_without_replacing() {
        let dir = TestDirectory::new();
        let storage = Storage::new(dir.0.join("storage"));
        let path = storage.resolve_upload_path("nested/a").unwrap();
        let (mut file, temp_path) = storage.create_upload_temp(&path, 1).await.unwrap();
        storage.write_upload_chunk(&mut file, b"new").await.unwrap();
        storage.sync_and_close_upload_temp(file).await.unwrap();
        fs::write(&path, b"keep").await.unwrap();
        let error = storage.publish_upload_temp(&temp_path, &path).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).await.unwrap(), b"keep");
        assert_eq!(fs::read(&temp_path).await.unwrap(), b"new");
        storage.remove_upload_temp_path(&temp_path).await.unwrap();
        assert!(!temp_path.exists());
    }

    #[tokio::test]
    async fn creates_empty_temp_and_parents_without_touching_final() {
        let dir = TestDirectory::new();
        let storage = Storage::new(dir.0.join("storage"));
        let path = storage.resolve_upload_path("папка/файл.txt").unwrap();
        let (file, temp_path) = storage.create_upload_temp(&path, 17).await.unwrap();
        assert_eq!(temp_path, storage.root().join("папка/файл.txt.nocloud-part-17"));
        assert_eq!(file.metadata().await.unwrap().len(), 0);
        assert!(!path.exists());
        drop(file);
        fs::write(&path, b"final").await.unwrap();
        let (file, _) = storage.create_upload_temp(&path, 18).await.unwrap();
        drop(file);
        assert_eq!(fs::read(&path).await.unwrap(), b"final");
    }

    #[tokio::test]
    async fn temp_collision_preserves_existing_bytes() {
        let dir = TestDirectory::new();
        let storage = Storage::new(&dir.0);
        let path = storage.resolve_upload_path("a.txt").unwrap();
        let temp_path = dir.0.join("a.txt.nocloud-part-1");
        fs::write(&temp_path, b"keep").await.unwrap();
        let error = storage.create_upload_temp(&path, 1).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(temp_path).await.unwrap(), b"keep");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn concurrent_temp_creation_has_one_winner() {
        let dir = TestDirectory::new();
        let storage = Storage::new(dir.0.join("storage"));
        let path = storage.resolve_upload_path("nested/a").unwrap();
        let (first, second) = tokio::join!(
            storage.create_upload_temp(&path, 1),
            storage.create_upload_temp(&path, 1),
        );
        let (file, error) = match (first, second) {
            (Ok(file), Err(error)) | (Err(error), Ok(file)) => (file, error),
            other => panic!("Ожидался один победитель: {other:?}"),
        };
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        drop(file);
    }

    #[tokio::test]
    async fn returns_parent_and_filename_io_errors() {
        let dir = TestDirectory::new();
        let blocked = dir.0.join("blocked");
        fs::write(&blocked, b"keep").await.unwrap();
        let storage = Storage::new(&blocked);
        let path = storage.resolve_upload_path("nested/a").unwrap();
        assert!(storage.create_upload_temp(&path, 1).await.is_err());
        assert_eq!(fs::read(blocked).await.unwrap(), b"keep");

        let storage = Storage::new(&dir.0);
        // Допустимое протокольное имя не обязано помещаться в ограничения ФС.
        let path = storage.resolve_upload_path(&"a".repeat(65535)).unwrap();
        assert!(storage.create_upload_temp(&path, 1).await.is_err());
    }

    #[test]
    fn resolves_portable_nested_paths() {
        let storage = Storage::new("storage");
        for name in ["папка/файл.txt", "папка\\файл.txt"] {
            assert_eq!(storage.resolve_upload_path(name).unwrap(),
                storage.root().join("папка").join("файл.txt"));
        }
        assert_eq!(storage.resolve_upload_path("a/b\\c.txt").unwrap(),
            storage.root().join("a").join("b").join("c.txt"));
        for name in ["a", ".hidden", "a..b", "COM10.txt", "console.txt", "мой файл.txt"] {
            assert_eq!(storage.resolve_upload_path(name).unwrap(), storage.root().join(name));
        }
    }

    #[test]
    fn rejects_empty_path() {
        assert_eq!(Storage::new("storage").resolve_upload_path(""),
            Err(StoragePathError::EmptyPath));
    }

    #[test]
    fn rejects_unsafe_paths_on_every_platform() {
        let storage = Storage::new("storage");
        for name in [
            "/file", "\\file", "C:/file", "C:\\file", "C:file", "C:",
            "//server/share/file", "\\\\server\\share\\file", "\\\\?\\C:\\file",
            "\\\\.\\NUL", "\\??\\C:\\file", "//?/UNC/server/share/file",
            "..", "../file", "a/../file", "a\\..\\file", "a/..\\file",
            ".", "./file", "a/./file", "a//file", "a\\\\file", "a/", "a\\",
            "a\0b", "a\nb", "a\u{7f}b", "file:stream", "file::$DATA", "a/C:file",
            "a.", "a ", "a. /file", ".. /file", "a<", "a>", "a\"", "a|", "a?", "a*",
            "CON", "con.txt", "PRN", "aux", "NUL.tar.gz", "COM1", "lpt9.txt",
            "COM¹.txt", "LPT²", "COM³", "CONIN$", "conout$.txt", "CON .txt",
            "dir/NUL/file", "dir\\LPT1.txt",
        ] {
            assert!(storage.resolve_upload_path(name).is_err(), "accepted {name:?}");
        }
    }

    #[test]
    fn resolves_under_configured_root_without_io() {
        for root in [PathBuf::new(), PathBuf::from("."), PathBuf::from("../storage"),
            std::env::current_dir().unwrap().join("storage")]
        {
            let storage = Storage::new(root.clone());
            let path = storage.resolve_upload_path("folder/file.txt").unwrap();
            assert_eq!(path, root.join("folder").join("file.txt"));
            assert!(path.starts_with(storage.root()));
        }
    }

    #[test]
    fn preserves_selected_directory() {
        let root = PathBuf::from("custom-storage").join("uploads");
        let storage = Storage::new(root.clone());
        assert_eq!(storage.root(), root.as_path());
        assert!(storage.root().is_relative());
    }

    #[test]
    fn clone_preserves_selected_directory() {
        let storage = Storage::new("storage");
        let cloned = storage.clone();
        assert_eq!(cloned.root(), Path::new("storage"));
    }
}
