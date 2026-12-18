use tokio::{io::{self, AsyncReadExt}, net::TcpStream};

use crate::protocol::{
    Header, UPLOAD_PREFIX_SIZE, UploadMetadata, decode_upload_name,
    decode_upload_prefix, validate_relative_path_length,
};


pub async fn handle(stream: &mut TcpStream, header: Header) -> io::Result<()> {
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
    // памяти и чтения имени. Содержимое пути и размеры тела здесь не проверяем.
    validate_relative_path_length(usize::from(prefix.name_size()))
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
    let metadata = UploadMetadata::new(prefix.file_size(), name);
    println!(
        "UPLOAD metadata: file_size={}, file_name={:?}",
        metadata.file_size(),
        metadata.file_name(),
    );
    // Метаданные ещё не проверены на безопасность пути и согласованность размеров.
    // Содержимое файла остаётся в потоке, ответ клиенту не отправляется.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::decode_header;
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
        handle(&mut server, header).await?;

        // После имени должен остаться контрольный байт содержимого файла.
        let mut content = Vec::new();
        server.read_to_end(&mut content).await?;
        assert_eq!(content, b"!");
        Ok(())
    }

    #[tokio::test]
    async fn handle_reads_name_without_consuming_content() {
        let name = "папка/файл.txt";
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(b'!');
        timeout(Duration::from_secs(5), receive_name(name.len() as u16, &bytes))
            .await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handle_returns_unexpected_eof_for_truncated_name() {
        let error = timeout(Duration::from_secs(5), receive_name(5, b"a.tx"))
            .await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}
