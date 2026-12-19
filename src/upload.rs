use std::path::Path;

use tokio::{fs::File, io::{self, AsyncReadExt}, net::TcpStream};

use crate::storage::Storage;
use crate::protocol::{
    Header, UPLOAD_PREFIX_SIZE, UploadMetadata, decode_upload_name,
    decode_upload_prefix, validate_relative_path_length, validate_upload_body_size,
    validate_upload_file_size,
};

// Временная настройка сервера: 1 ГиБ содержимого файла, не размер сетевого буфера.
// Позднее лимит будет передаваться из конфигурации сервера.
const MAX_FILE_SIZE: u64 = 1024 * 1024 * 1024;
const FILE_BUFFER_SIZE: usize = 64 * 1024;

pub async fn handle(stream: &mut TcpStream, header: Header, storage: &Storage) -> io::Result<()> {
    println!("Обработчик UPLOAD получил заголовок: {header:?}");

    // Поток стоит сразу после общего заголовка. Первые 10 байт тела —
    // размер файла (8 байт) и длина имени (2 байта).
    let mut prefix_buffer = [0_u8; UPLOAD_PREFIX_SIZE];
    // read_exact ждёт заполнения всего буфера, даже если TCP доставляет его
    // частями. При обрыве раньше 10 байт оператор ? вернёт ошибку вызывающему коду.
    stream.read_exact(&mut prefix_buffer).await?;

    let prefix = decode_upload_prefix(&prefix_buffer).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Ошибка разбора префикса UPLOAD: {error}"),
        )
    })?;

    // Семантика длины проверяется отдельно от бинарного формата, до выделения
    // памяти и чтения имени. Содержимое пути этот валидатор не проверяет.
    validate_relative_path_length(usize::from(prefix.name_size()))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    validate_upload_body_size(header.body_size(), prefix.name_size(), prefix.file_size())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    validate_upload_file_size(prefix.file_size(), MAX_FILE_SIZE)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    println!(
        "UPLOAD: file_size={}, name_size={}",
        prefix.file_size(),
        prefix.name_size(),
    );
    // Выделяем память только под проверенную длину имени, не под содержимое файла.
    // Сетевые ошибки возвращаем без преобразования; декодирование выполняет протокол.
    let mut name_buffer = vec![0_u8; usize::from(prefix.name_size())];
    stream.read_exact(&mut name_buffer).await?;
    let name = decode_upload_name(name_buffer)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let path = storage.resolve_upload_path(&name)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let metadata = UploadMetadata::new(prefix.file_size(), name);
    println!(
        "UPLOAD metadata: file_size={}, file_name={:?}",
        metadata.file_size(),
        metadata.file_name(),
    );
    println!("Каталог хранения UPLOAD: {}", storage.root().display());
    println!("Лексический путь UPLOAD: {path:?}");
    let (mut temp_file, temp_path) = storage.create_upload_temp(&path, header.request_id()).await?;
    println!("Создан временный файл UPLOAD: {temp_path:?}");
    if let Err(error) = receive_content(stream, &mut temp_file, metadata.file_size(), storage).await {
        // Незавершённая передача: закрываем файл и удаляем частичную загрузку.
        return Err(cleanup_failed_upload(storage, Some(temp_file), &temp_path, error).await);
    }
    println!("Принято содержимое UPLOAD во временный файл: {} байт", metadata.file_size());
    // Сначала сбрасываем данные на диск и закрываем дескриптор, затем публикуем.
    if let Err(error) = storage.sync_and_close_upload_temp(temp_file).await {
        return Err(cleanup_failed_upload(storage, None, &temp_path, error).await);
    }
    if let Err(error) = storage.publish_upload_temp(&temp_path, &path).await {
        // Конфликт итогового имени или ошибка ФС: существующий файл не заменён,
        // временный файл больше не нужен.
        return Err(cleanup_failed_upload(storage, None, &temp_path, error).await);
    }
    // Успешный hard_link — точка завершения операции: итоговый файл уже
    // опубликован без замены. Удаление временного имени лишь очистка и не
    // отменяет успешную публикацию. RESPONSE относится к шагу 17.
    match storage.remove_upload_temp_path(&temp_path).await {
        Ok(()) => println!("Файл UPLOAD опубликован: {path:?}"),
        Err(error) => eprintln!(
            "Файл UPLOAD опубликован, но временное имя {temp_path:?} не удалено: {error}"
        ),
    }
    Ok(())
}

async fn cleanup_failed_upload(
    storage: &Storage,
    temp_file: Option<File>,
    temp_path: &Path,
    error: io::Error,
) -> io::Error {
    let cleanup_result = match temp_file {
        Some(file) => storage.remove_upload_temp(file, temp_path).await,
        None => storage.remove_upload_temp_path(temp_path).await,
    };
    match cleanup_result {
        Ok(()) => println!("Временный файл UPLOAD удалён после незавершённой передачи: {temp_path:?}"),
        Err(cleanup_error) => {
            eprintln!("Не удалось удалить временный файл UPLOAD {temp_path:?}: {cleanup_error}");
            return io::Error::new(
                error.kind(),
                format!("{error}; ошибка удаления временного файла {temp_path:?}: {cleanup_error}"),
            );
        }
    }
    error
}

async fn receive_content(
    stream: &mut TcpStream,
    temp_file: &mut File,
    file_size: u64,
    storage: &Storage,
) -> io::Result<()> {
    // Фиксированный буфер в куче, независимо от заявленного размера файла.
    let mut buffer = vec![0_u8; FILE_BUFFER_SIZE];
    let mut remaining_file_bytes = file_size;
    while remaining_file_bytes > 0 {
        // Сначала ограничиваем u64 длиной буфера, затем преобразуем в usize.
        // Чтение не должно захватывать заголовок следующего сообщения.
        let chunk_size = remaining_file_bytes.min(buffer.len() as u64) as usize;
        let bytes_read = stream.read(&mut buffer[..chunk_size]).await?;
        if bytes_read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof,
                format!("Оборвано содержимое UPLOAD: осталось {remaining_file_bytes} байт")));
        }
        storage.write_upload_chunk(temp_file, &buffer[..bytes_read]).await?;
        remaining_file_bytes -= bytes_read as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::decode_header;
    use crate::storage::tests::TestDirectory;
    use tokio::{io::AsyncWriteExt, net::TcpListener, time::{Duration, timeout}};

    async fn receive_name(name_size: u16, bytes: &[u8]) -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        let (mut server, _) = listener.accept().await?;
        let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
        prefix[..8].copy_from_slice(&1_u64.to_be_bytes());
        prefix[8..].copy_from_slice(&name_size.to_be_bytes());
        client.write_all(&prefix).await?;
        client.write_all(bytes).await?;
        client.shutdown().await?;

        let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
        header_bytes[..4].copy_from_slice(b"NCLD");
        header_bytes[4] = 1;
        header_bytes[5] = 1;
        let body_size = UPLOAD_PREFIX_SIZE as u64 + u64::from(name_size) + 1;
        header_bytes[12..].copy_from_slice(&body_size.to_be_bytes());
        let header = decode_header(&header_bytes).unwrap();
        let dir = TestDirectory::new();
        let storage = Storage::new(dir.0.join("storage"));
        let result = handle(&mut server, header, &storage).await;
        if result.is_ok() {
            let name = std::str::from_utf8(&bytes[..usize::from(name_size)]).unwrap();
            let path = storage.resolve_upload_path(name).unwrap();
            let mut temp_name = path.file_name().unwrap().to_os_string();
            temp_name.push(".nocloud-part-0");
            assert_eq!(tokio::fs::read(&path).await.unwrap(), b"!");
            assert!(!path.with_file_name(temp_name).exists());
        } else {
            assert!(!storage.root().exists());
        }
        if let Err(error) = &result {
            if error.get_ref().and_then(|inner| inner.downcast_ref::<crate::storage::StoragePathError>()).is_none() {
                return result;
            }
        }

        // И после отказа хранилища содержимое должно остаться непрочитанным.
        let mut content = Vec::new();
        server.read_to_end(&mut content).await?;
        if result.is_ok() {
            assert!(content.is_empty());
        } else {
            assert_eq!(content, b"!");
        }
        result
    }

    #[tokio::test]
    async fn handle_reads_name_and_content() {
        let name = "папка/файл.txt";
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(b'!');
        timeout(Duration::from_secs(5), receive_name(name.len() as u16, &bytes))
            .await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handle_rejects_storage_paths_without_consuming_content() {
        timeout(Duration::from_secs(5), async {
            for name in ["../file", "a\\..\\file", "/file", "C:file", "file:stream", "NUL.txt", "a\0b"] {
                let mut bytes = name.as_bytes().to_vec();
                bytes.push(b'!');
                let error = receive_name(name.len() as u16, &bytes).await.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.get_ref().unwrap().downcast_ref::<crate::storage::StoragePathError>(),
                    Some(&crate::storage::StoragePathError::InvalidComponent));
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn handle_rejects_invalid_utf8_before_storage_validation() {
        let error = timeout(Duration::from_secs(5), receive_name(1, &[0xff]))
            .await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.get_ref().unwrap().downcast_ref::<crate::protocol::UploadNameError>(),
            Some(&crate::protocol::UploadNameError::InvalidUtf8));
    }

    #[tokio::test]
    async fn handle_rejects_invalid_sizes_before_reading_name() {
        timeout(Duration::from_secs(5), async {
            for (file_size, body_size, expected_error) in [
                (0_u64, 10_u64, crate::protocol::UploadBodySizeError::SizeMismatch {
                    expected: 11, declared: 10,
                }),
                (0, 12, crate::protocol::UploadBodySizeError::SizeMismatch {
                    expected: 11, declared: 12,
                }),
                (u64::MAX, 0, crate::protocol::UploadBodySizeError::SizeOverflow),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
                let (mut server, _) = listener.accept().await.unwrap();
                let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
                prefix[..8].copy_from_slice(&file_size.to_be_bytes());
                prefix[8..].copy_from_slice(&1_u16.to_be_bytes());
                client.write_all(&prefix).await.unwrap();

                let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
                header_bytes[..4].copy_from_slice(b"NCLD");
                header_bytes[4] = 1;
                header_bytes[5] = 1;
                header_bytes[12..].copy_from_slice(&body_size.to_be_bytes());
                let header = decode_header(&header_bytes).unwrap();
                // Клиент не отправляет имя и не закрывает поток: отказ не должен ждать чтения.
                let error = handle(&mut server, header, &Storage::new("storage")).await.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(
                    error.get_ref().unwrap().downcast_ref::<crate::protocol::UploadBodySizeError>(),
                    Some(&expected_error),
                );
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn handle_checks_file_limit_before_reading_name() {
        timeout(Duration::from_secs(5), async {
            for file_size in [0, MAX_FILE_SIZE, MAX_FILE_SIZE + 1] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
                let (mut server, _) = listener.accept().await.unwrap();
                let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
                prefix[..8].copy_from_slice(&file_size.to_be_bytes());
                prefix[8..].copy_from_slice(&1_u16.to_be_bytes());
                client.write_all(&prefix).await.unwrap();

                let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
                header_bytes[..4].copy_from_slice(b"NCLD");
                header_bytes[4] = 1;
                header_bytes[5] = 1;
                let body_size = UPLOAD_PREFIX_SIZE as u64 + 1 + file_size;
                header_bytes[12..].copy_from_slice(&body_size.to_be_bytes());
                let header = decode_header(&header_bytes).unwrap();
                if file_size > MAX_FILE_SIZE {
                    // Имя не отправлено, поток открыт: отказ не должен ожидать чтения.
                    let error = handle(&mut server, header, &Storage::new("storage")).await.unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                    assert_eq!(
                        error.get_ref().unwrap().downcast_ref::<crate::protocol::UploadFileSizeError>(),
                        Some(&crate::protocol::UploadFileSizeError::FileTooLarge {
                            file_size, max_file_size: MAX_FILE_SIZE,
                        }),
                    );
                } else {
                    // Граница разрешена, но без содержимого теперь ожидается EOF,
                    // а не успешное завершение. Гигабайт данных не выделяем.
                    client.write_all(b"a").await.unwrap();
                    client.shutdown().await.unwrap();
                    let dir = TestDirectory::new();
                    let storage = Storage::new(dir.0.join("storage"));
                    let result = handle(&mut server, header, &storage).await;
                    let temp_path = storage.root().join("a.nocloud-part-0");
                    let final_path = storage.root().join("a");
                    if file_size == 0 {
                        result.unwrap();
                        assert_eq!(tokio::fs::metadata(&final_path).await.unwrap().len(), 0);
                    } else {
                        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
                        assert!(!final_path.exists());
                    }
                    assert!(!temp_path.exists());
                    assert!(storage.root().exists());
                }
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn handle_returns_creation_error_without_consuming_content() {
        timeout(Duration::from_secs(5), async {
            let dir = TestDirectory::new();
            let storage = Storage::new(&dir.0);
            let temp_path = dir.0.join("a.nocloud-part-17");
            tokio::fs::write(&temp_path, b"keep").await.unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
            prefix[..8].copy_from_slice(&1_u64.to_be_bytes());
            prefix[8..].copy_from_slice(&1_u16.to_be_bytes());
            client.write_all(&prefix).await.unwrap();
            client.write_all(b"a!").await.unwrap();
            let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
            header_bytes[..4].copy_from_slice(b"NCLD");
            header_bytes[4] = 1;
            header_bytes[5] = 1;
            header_bytes[8..12].copy_from_slice(&17_u32.to_be_bytes());
            header_bytes[12..].copy_from_slice(&12_u64.to_be_bytes());
            let header = decode_header(&header_bytes).unwrap();
            let error = handle(&mut server, header, &storage).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            let mut content = [0_u8; 1];
            server.read_exact(&mut content).await.unwrap();
            assert_eq!(&content, b"!");
            assert_eq!(tokio::fs::read(temp_path).await.unwrap(), b"keep");
            assert!(!dir.0.join("a").exists());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn handle_streams_exact_content_and_leaves_next_header() {
        timeout(Duration::from_secs(10), async {
            for size in [0, 1, FILE_BUFFER_SIZE - 1, FILE_BUFFER_SIZE,
                FILE_BUFFER_SIZE + 1, FILE_BUFFER_SIZE * 3 + 17]
            {
                let dir = TestDirectory::new();
                let storage = Storage::new(&dir.0);
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
                let (mut server, _) = listener.accept().await.unwrap();
                let content: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
                let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
                prefix[..8].copy_from_slice(&(size as u64).to_be_bytes());
                prefix[8..].copy_from_slice(&1_u16.to_be_bytes());
                let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
                header_bytes[..4].copy_from_slice(b"NCLD");
                header_bytes[4] = 1;
                header_bytes[5] = 1;
                let body_size = UPLOAD_PREFIX_SIZE as u64 + 1 + size as u64;
                header_bytes[12..].copy_from_slice(&body_size.to_be_bytes());
                let header = decode_header(&header_bytes).unwrap();
                let send = async {
                    client.write_all(&prefix).await.unwrap();
                    client.write_all(b"a").await.unwrap();
                    // Записи разной длины не обязаны совпадать с TCP-чтениями.
                    for chunk in content.chunks(997) {
                        client.write_all(chunk).await.unwrap();
                        tokio::task::yield_now().await;
                    }
                    client.write_all(&header_bytes).await.unwrap();
                    // Не закрываем поток: завершение определяется размером, не EOF.
                };
                let (_, result) = tokio::join!(send, handle(&mut server, header, &storage));
                result.unwrap();
                assert_eq!(tokio::fs::read(dir.0.join("a")).await.unwrap(), content);
                assert!(!dir.0.join("a.nocloud-part-0").exists());
                let mut next = [0_u8; crate::protocol::HEADER_SIZE];
                server.read_exact(&mut next).await.unwrap();
                assert_eq!(next, header_bytes);
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn handle_removes_temp_when_final_file_exists() {
        timeout(Duration::from_secs(5), async {
            let dir = TestDirectory::new();
            let storage = Storage::new(dir.0.join("storage"));
            let final_path = storage.resolve_upload_path("a").unwrap();
            tokio::fs::create_dir_all(storage.root()).await.unwrap();
            tokio::fs::write(&final_path, b"keep").await.unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
            prefix[..8].copy_from_slice(&3_u64.to_be_bytes());
            prefix[8..].copy_from_slice(&1_u16.to_be_bytes());
            let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
            header_bytes[..4].copy_from_slice(b"NCLD");
            header_bytes[4] = 1;
            header_bytes[5] = 1;
            header_bytes[12..].copy_from_slice(&14_u64.to_be_bytes());
            let header = decode_header(&header_bytes).unwrap();
            let send = async {
                client.write_all(&prefix).await.unwrap();
                client.write_all(b"anew").await.unwrap();
                client.shutdown().await.unwrap();
            };
            let (_, result) = tokio::join!(send, handle(&mut server, header, &storage));
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"keep");
            assert!(!storage.root().join("a.nocloud-part-0").exists());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn handle_removes_temp_after_truncated_multi_chunk_content() {
        timeout(Duration::from_secs(5), async {
            let dir = TestDirectory::new();
            let storage = Storage::new(dir.0.join("storage"));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            // Передаём больше одного буфера, но меньше заявленного размера:
            // первый буфер успевает записаться, затем возникает EOF.
            let file_size = FILE_BUFFER_SIZE as u64 + 100;
            let partial = vec![0xA5_u8; FILE_BUFFER_SIZE + 50];
            let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
            prefix[..8].copy_from_slice(&file_size.to_be_bytes());
            prefix[8..].copy_from_slice(&1_u16.to_be_bytes());
            let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
            header_bytes[..4].copy_from_slice(b"NCLD");
            header_bytes[4] = 1;
            header_bytes[5] = 1;
            let body_size = UPLOAD_PREFIX_SIZE as u64 + 1 + file_size;
            header_bytes[12..].copy_from_slice(&body_size.to_be_bytes());
            let header = decode_header(&header_bytes).unwrap();
            let send = async {
                client.write_all(&prefix).await.unwrap();
                client.write_all(b"a").await.unwrap();
                client.write_all(&partial).await.unwrap();
                client.shutdown().await.unwrap();
            };
            let (_, result) = tokio::join!(send, handle(&mut server, header, &storage));
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            assert!(!storage.root().join("a.nocloud-part-0").exists());
            assert!(!storage.root().join("a").exists());
            assert!(storage.root().exists());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn handle_returns_unexpected_eof_for_truncated_name() {
        let error = timeout(Duration::from_secs(5), receive_name(5, b"a.tx"))
            .await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}
