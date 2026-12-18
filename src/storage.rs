use std::path::{Component, Path, PathBuf};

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
    /// политики при создании/публикации файла относится к будущему файловому IO.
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
mod tests {
    use super::*;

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
