use std::path::Path;

use tokio::{fs::File, io::{self, AsyncReadExt, AsyncWriteExt}, net::TcpStream};

use crate::storage::Storage;
use crate::protocol::{
    Header, Response, ResponseStatus, UPLOAD_PREFIX_SIZE, UploadMetadata,
    decode_upload_name, decode_upload_prefix, validate_relative_path_length,
    validate_upload_body_size, validate_upload_file_size,
};

// Временная настройка сервера: 1 ГиБ содержимого файла, не размер сетевого буфера.
// Позднее лимит будет передаваться из конфигурации сервера.
const MAX_FILE_SIZE: u64 = 1024 * 1024 * 1024;
const FILE_BUFFER_SIZE: usize = 64 * 1024;

struct UploadFailure {
    status: ResponseStatus,
    error: io::Error,
}

impl UploadFailure {
    fn protocol(
        status: ResponseStatus,
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self { status, error: io::Error::new(io::ErrorKind::InvalidData, error) }
    }

    fn transfer(error: io::Error) -> Self {
        Self { status: ResponseStatus::TransferInterrupted, error }
    }

    fn storage(error: io::Error) -> Self {
        let status = match error.kind() {
            io::ErrorKind::AlreadyExists => ResponseStatus::FileExists,
            io::ErrorKind::PermissionDenied => ResponseStatus::AccessDenied,
            io::ErrorKind::StorageFull => ResponseStatus::NotEnoughSpace,
            _ => ResponseStatus::FileSystemError,
        };
        Self { status, error }
    }
}

pub async fn handle(stream: &mut TcpStream, header: Header, storage: &Storage) -> io::Result<()> {
    let request_id = header.request_id();
    match handle_upload(stream, &header, storage).await {
        Ok(()) => {
            let response = Response::success();
            println!(
                "Отправка RESPONSE UPLOAD: request_id={request_id}, status={}",
                response.status().code(),
            );
            send_response(stream, request_id, &response).await
        }
        Err(failure) => {
            let response = Response::error(failure.status);
            println!(
                "UPLOAD завершился ошибкой: request_id={request_id}, status={} ({})",
                response.status().code(),
                response.status().message(),
            );
            if let Err(response_error) = send_response(stream, request_id, &response).await {
                eprintln!("Не удалось отправить RESPONSE UPLOAD: {response_error}");
            }
            Err(failure.error)
        }
    }
}

/// Отправляет бинарное сообщение RESPONSE вместо текстовой строки.
pub(crate) async fn send_response(
    stream: &mut TcpStream,
    request_id: u32,
    response: &Response,
) -> io::Result<()> {
    stream.write_all(&response.encode(request_id)).await?;
    stream.flush().await
}

async fn handle_upload(
    stream: &mut TcpStream,
    header: &Header,
    storage: &Storage,
) -> Result<(), UploadFailure> {
    println!("Обработчик UPLOAD получил заголовок: {header:?}");

    // Поток стоит сразу после общего заголовка. Первые 10 байт тела —
    // размер файла (8 байт) и длина имени (2 байта).
    let mut prefix_buffer = [0_u8; UPLOAD_PREFIX_SIZE];
    // read_exact ждёт заполнения всего буфера, даже если TCP доставляет его
    // частями. При обрыве раньше 10 байт возвращается ошибка передачи.
    stream.read_exact(&mut prefix_buffer).await.map_err(UploadFailure::transfer)?;

    let prefix = decode_upload_prefix(&prefix_buffer).map_err(|error| {
        UploadFailure::protocol(ResponseStatus::InvalidHeader, error)
    })?;

    // Семантика длины проверяется отдельно от бинарного формата, до выделения
    // памяти и чтения имени. Содержимое пути этот валидатор не проверяет.
    validate_relative_path_length(usize::from(prefix.name_size()))
        .map_err(|error| UploadFailure::protocol(ResponseStatus::InvalidFileName, error))?;

    validate_upload_body_size(header.body_size(), prefix.name_size(), prefix.file_size())
        .map_err(|error| UploadFailure::protocol(ResponseStatus::InvalidHeader, error))?;

    validate_upload_file_size(prefix.file_size(), MAX_FILE_SIZE)
        .map_err(|error| UploadFailure::protocol(ResponseStatus::InvalidHeader, error))?;

    println!(
        "UPLOAD: file_size={}, name_size={}",
        prefix.file_size(),
        prefix.name_size(),
    );
    // Выделяем память только под проверенную длину имени, не под содержимое файла.
    // Сетевые ошибки возвращаем без преобразования; декодирование выполняет протокол.
    let mut name_buffer = vec![0_u8; usize::from(prefix.name_size())];
    stream.read_exact(&mut name_buffer).await.map_err(UploadFailure::transfer)?;
    let name = decode_upload_name(name_buffer).map_err(|error| {
        UploadFailure::protocol(ResponseStatus::InvalidFileName, error)
    })?;
    let path = storage.resolve_upload_path(&name).map_err(|error| {
        UploadFailure::protocol(ResponseStatus::InvalidFileName, error)
    })?;
    let metadata = UploadMetadata::new(prefix.file_size(), name);
    println!(
        "UPLOAD metadata: file_size={}, file_name={:?}",
        metadata.file_size(),
        metadata.file_name(),
    );
    println!("Каталог хранения UPLOAD: {}", storage.root().display());
    println!("Лексический путь UPLOAD: {path:?}");
    let (mut temp_file, temp_path) = storage
        .create_upload_temp(&path, header.request_id())
        .await
        .map_err(UploadFailure::storage)?;
    println!("Создан временный файл UPLOAD: {temp_path:?}");
    if let Err(failure) = receive_content(stream, &mut temp_file, metadata.file_size(), storage).await {
        // Незавершённая передача: закрываем файл и удаляем частичную загрузку.
        return Err(cleanup_failed_upload(storage, Some(temp_file), &temp_path, failure).await);
    }
    println!("Принято содержимое UPLOAD во временный файл: {} байт", metadata.file_size());
    // Сначала сбрасываем данные на диск и закрываем дескриптор, затем публикуем.
    if let Err(error) = storage.sync_and_close_upload_temp(temp_file).await {
        return Err(cleanup_failed_upload(
            storage,
            None,
            &temp_path,
            UploadFailure::storage(error),
        ).await);
    }
    if let Err(error) = storage.publish_upload_temp(&temp_path, &path).await {
        // Конфликт итогового имени или ошибка ФС: существующий файл не заменён,
        // временный файл больше не нужен.
        return Err(cleanup_failed_upload(
            storage,
            None,
            &temp_path,
            UploadFailure::storage(error),
        ).await);
    }
    // Успешный hard_link — точка завершения операции: итоговый файл уже
    // опубликован без замены. Удаление временного имени лишь очистка и не
    // отменяет успешную публикацию. RESPONSE отправляется в handle().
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
    failure: UploadFailure,
) -> UploadFailure {
    let cleanup_result = match temp_file {
        Some(file) => storage.remove_upload_temp(file, temp_path).await,
        None => storage.remove_upload_temp_path(temp_path).await,
    };
    match cleanup_result {
        Ok(()) => println!("Временный файл UPLOAD удалён после незавершённой передачи: {temp_path:?}"),
        Err(cleanup_error) => {
            eprintln!("Не удалось удалить временный файл UPLOAD {temp_path:?}: {cleanup_error}");
            return UploadFailure {
                status: failure.status,
                error: io::Error::new(
                    failure.error.kind(),
                    format!(
                        "{}; ошибка удаления временного файла {temp_path:?}: {cleanup_error}",
                        failure.error,
                    ),
                ),
            };
        }
    }
    failure
}

async fn receive_content(
    stream: &mut TcpStream,
    temp_file: &mut File,
    file_size: u64,
    storage: &Storage,
) -> Result<(), UploadFailure> {
    // Фиксированный буфер в куче, независимо от заявленного размера файла.
    let mut buffer = vec![0_u8; FILE_BUFFER_SIZE];
    let mut remaining_file_bytes = file_size;
    while remaining_file_bytes > 0 {
        // Сначала ограничиваем u64 длиной буфера, затем преобразуем в usize.
        // Чтение не должно захватывать заголовок следующего сообщения.
        let chunk_size = remaining_file_bytes.min(buffer.len() as u64) as usize;
        let bytes_read = stream.read(&mut buffer[..chunk_size]).await.map_err(UploadFailure::transfer)?;
        if bytes_read == 0 {
            return Err(UploadFailure::transfer(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("Оборвано содержимое UPLOAD: осталось {remaining_file_bytes} байт"),
            )));
        }
        storage.write_upload_chunk(temp_file, &buffer[..bytes_read]).await
            .map_err(UploadFailure::storage)?;
        remaining_file_bytes -= bytes_read as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::decode_header;
    use crate::storage::tests::TestDirectory;
    use tokio::{net::TcpListener, time::{Duration, timeout}};

    async fn read_response(stream: &mut TcpStream) -> (u32, u16, String) {
        let mut header = [0_u8; crate::protocol::HEADER_SIZE];
        stream.read_exact(&mut header).await.unwrap();
        assert_eq!(&header[..4], b"NCLD");
        assert_eq!(header[4], 1);
        assert_eq!(header[5], 0x80);
        assert_eq!(&header[6..8], &[0, 0]);
        let request_id = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
        let body_size = u64::from_be_bytes(header[12..20].try_into().unwrap()) as usize;
        assert!(body_size >= crate::protocol::RESPONSE_PREFIX_SIZE);
        let mut body = vec![0_u8; body_size];
        stream.read_exact(&mut body).await.unwrap();
        let status = u16::from_be_bytes([body[0], body[1]]);
        let message_size = u16::from_be_bytes([body[2], body[3]]) as usize;
        assert_eq!(body_size, crate::protocol::RESPONSE_PREFIX_SIZE + message_size);
        let message = String::from_utf8(body[4..].to_vec()).unwrap();
        (request_id, status, message)
    }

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
    async fn handle_sends_invalid_file_name_response() {
        timeout(Duration::from_secs(5), async {
            let dir = TestDirectory::new();
            let storage = Storage::new(dir.0.join("storage"));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let name = b"../file";
            let mut prefix = [0_u8; UPLOAD_PREFIX_SIZE];
            prefix[8..].copy_from_slice(&(name.len() as u16).to_be_bytes());
            client.write_all(&prefix).await.unwrap();
            client.write_all(name).await.unwrap();
            let mut header_bytes = [0_u8; crate::protocol::HEADER_SIZE];
            header_bytes[..4].copy_from_slice(b"NCLD");
            header_bytes[4] = 1;
            header_bytes[5] = 1;
            header_bytes[8..12].copy_from_slice(&0x1122_3344_u32.to_be_bytes());
            header_bytes[12..].copy_from_slice(&(UPLOAD_PREFIX_SIZE as u64 + name.len() as u64).to_be_bytes());
            let header = decode_header(&header_bytes).unwrap();
            let error = handle(&mut server, header, &storage).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.get_ref().unwrap().downcast_ref::<crate::storage::StoragePathError>(),
                Some(&crate::storage::StoragePathError::InvalidComponent),
            );
            let (request_id, status, message) = read_response(&mut client).await;
            assert_eq!(request_id, 0x1122_3344);
            assert_eq!(status, 3);
            assert_eq!(message, "invalid file name");
            assert!(!storage.root().exists());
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
                let (_, status, message) = read_response(&mut client).await;
                assert_eq!(status, 2);
                assert_eq!(message, "invalid header");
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
                    let (_, status, message) = read_response(&mut client).await;
                    assert_eq!(status, 2);
                    assert_eq!(message, "invalid header");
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
            let (request_id, status, message) = read_response(&mut client).await;
            assert_eq!(request_id, 17);
            assert_eq!(status, 4);
            assert_eq!(message, "file already exists");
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
                header_bytes[8..12].copy_from_slice(&0x1234_5678_u32.to_be_bytes());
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
                let (request_id, status, message) = read_response(&mut client).await;
                assert_eq!(request_id, 0x1234_5678);
                assert_eq!(status, 0);
                assert_eq!(message, "OK");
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
            header_bytes[8..12].copy_from_slice(&0x0102_0304_u32.to_be_bytes());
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
            let (request_id, status, message) = read_response(&mut client).await;
            assert_eq!(request_id, 0x0102_0304);
            assert_eq!(status, 4);
            assert_eq!(message, "file already exists");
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
            header_bytes[8..12].copy_from_slice(&0x0A0B_0C0D_u32.to_be_bytes());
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
            let (request_id, status, message) = read_response(&mut client).await;
            assert_eq!(request_id, 0x0A0B_0C0D);
            assert_eq!(status, 7);
            assert_eq!(message, "transfer interrupted");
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
