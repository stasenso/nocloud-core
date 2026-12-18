use std::path::{Path, PathBuf};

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
}

#[cfg(test)]
mod tests {
    use super::*;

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
