use std::{
    io,
    net::SocketAddr,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use crate::{protocol::{
    Command, HEADER_SIZE, Header, HeaderError, Response, ResponseStatus, decode_header,
}, storage::Storage, upload};

struct IncomingMessage {
    header: Header,
}

pub struct Connection {
    id: u64,
    client_addr: SocketAddr,
    stream: TcpStream,
    storage: Storage,
    message_count: u64,
}

impl Connection {
    pub fn new(
        id: u64,
        client_addr: SocketAddr,
        stream: TcpStream,
        storage: Storage,
    ) -> Self {
        Self {
            id,
            client_addr,
            stream,
            storage,
            message_count: 0,
        }
    }

    pub async fn run(mut self) -> io::Result<()> {
        println!(
            "Соединение {} установлено с {}",
            self.id,
            self.client_addr
        );

        while let Some(message) = self.read_message().await? {
            self.message_count += 1;
            self.print_message(message).await?;
        }

        println!(
            "Соединение {} с {} закрыто клиентом",
            self.id,
            self.client_addr
        );

        Ok(())
    }

    async fn read_message(
        &mut self,
    ) -> io::Result<Option<IncomingMessage>> {
        let Some(header) = self.read_header().await? else {
            return Ok(None);
        };
        //Заголовок скачен и валиден. Получаем команду из заголовка
        match header.command() {
            Command::Upload => {
                println!("Команда UPLOAD");
                let message = IncomingMessage { header: header.clone() };
                upload::handle(&mut self.stream, header, &self.storage).await.map_err(|error| {
                   io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Ошибка UPLOAD:{error:}")
                   )
                })?;
                // RESPONSE уже отправлен; возвращаемся в цикл чтения следующего сообщения.
                return Ok(Some(message));
            }

            Command::Download => {
                println!("Команда DOWNLOAD");
            }

            Command::Delete => {
                println!("Команда DELETE");
            }

            Command::Stat => {
                println!("Команда STAT");
            }

            Command::FileData => {
                println!("Команда FILEDATA");
            }

            Command::Response => {
                println!("Команда RESPONSE");
            }
        }


        //let body = self.read_body(header.body_size()).await?;

        Ok(None)
    }

    async fn read_header(&mut self) -> io::Result<Option<Header>> {
        let mut buffer = [0_u8; HEADER_SIZE];

        // Первый байт читаем отдельно, чтобы отличить нормальное
        // закрытие соединения от оборванного заголовка.
        let bytes_read = self.stream.read(&mut buffer[..1]).await?;

        if bytes_read == 0 {
            return Ok(None);
        }

        // Читаем остальную часть буфера от 1 до конца общего заголовка
        self.stream.read_exact(&mut buffer[1..HEADER_SIZE]).await?;

        //Парсим скачанный заголовок через nocloud_core::protocol parse_header
        let header = match decode_header(&buffer) {
            Ok(header) => header,
            Err(error) => {
                // Некорректный magic закрывает соединение без ответа по спецификации.
                // Для известного 20-байтового заголовка с неверной версией/командой/флагами
                // отправляем RESPONSE с тем же request_id и кодом ошибки.
                let status = match &error {
                    HeaderError::UnsupportedVersion(_) => Some(ResponseStatus::UnsupportedVersion),
                    HeaderError::UnsupportedCommand(_) => Some(ResponseStatus::UnknownCommand),
                    HeaderError::UnsupportedFlagSet(_) => Some(ResponseStatus::InvalidHeader),
                    HeaderError::InvalidFormat => None,
                };
                if let Some(status) = status {
                    let request_id = u32::from_be_bytes([
                        buffer[8], buffer[9], buffer[10], buffer[11],
                    ]);
                    let response = Response::error(status);
                    println!(
                        "Отправка RESPONSE на ошибку заголовка: request_id={request_id}, status={}",
                        response.status().code(),
                    );
                    if let Err(response_error) = upload::send_response(
                        &mut self.stream, request_id, &response,
                    ).await {
                        eprintln!("Не удалось отправить RESPONSE на ошибку заголовка: {response_error}");
                    }
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Ошибка разбора заголовка: {error:?}"),
                ));
            }
        };
        Ok(Some(header))
    }

    async fn print_message(
        &mut self,
        message: IncomingMessage,
    ) -> io::Result<()> {
        println!(
            "Соединение {}: сообщение №{}, заголовок: {:?}",
            self.id,
            self.message_count,
            message.header
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::tests::TestDirectory;
    use tokio::{net::TcpListener, time::{Duration, timeout}};

    async fn send_upload(client: &mut TcpStream, request_id: u32, name: &[u8], content: &[u8]) {
        let mut header = [0_u8; HEADER_SIZE];
        header[..4].copy_from_slice(b"NCLD");
        header[4] = 1;
        header[5] = 1;
        header[8..12].copy_from_slice(&request_id.to_be_bytes());
        let body_size = 10 + name.len() as u64 + content.len() as u64;
        header[12..].copy_from_slice(&body_size.to_be_bytes());
        let mut prefix = [0_u8; 10];
        prefix[..8].copy_from_slice(&(content.len() as u64).to_be_bytes());
        prefix[8..].copy_from_slice(&(name.len() as u16).to_be_bytes());
        client.write_all(&header).await.unwrap();
        client.write_all(&prefix).await.unwrap();
        client.write_all(name).await.unwrap();
        client.write_all(content).await.unwrap();
    }

    async fn read_response(client: &mut TcpStream) -> (u32, u16, String) {
        let mut header = [0_u8; HEADER_SIZE];
        client.read_exact(&mut header).await.unwrap();
        assert_eq!(&header[..4], b"NCLD");
        assert_eq!(header[4], 1);
        assert_eq!(header[5], 0x80);
        let request_id = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
        let body_size = u64::from_be_bytes(header[12..20].try_into().unwrap()) as usize;
        let mut body = vec![0_u8; body_size];
        client.read_exact(&mut body).await.unwrap();
        let status = u16::from_be_bytes([body[0], body[1]]);
        let message_size = u16::from_be_bytes([body[2], body[3]]) as usize;
        assert_eq!(body_size, 4 + message_size);
        let message = String::from_utf8(body[4..].to_vec()).unwrap();
        (request_id, status, message)
    }

    #[tokio::test]
    async fn upload_response_returns_to_read_loop() {
        timeout(Duration::from_secs(5), async {
            let dir = TestDirectory::new();
            let storage = Storage::new(dir.0.join("storage"));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (server, addr) = listener.accept().await.unwrap();
            let task = tokio::spawn(Connection::new(1, addr, server, storage.clone()).run());

            send_upload(&mut client, 11, b"a", b"first").await;
            let (request_id, status, message) = read_response(&mut client).await;
            assert_eq!((request_id, status), (11, 0));
            assert_eq!(message, "OK");

            send_upload(&mut client, 12, b"b", b"second").await;
            let (request_id, status, message) = read_response(&mut client).await;
            assert_eq!((request_id, status), (12, 0));
            assert_eq!(message, "OK");

            assert_eq!(tokio::fs::read(storage.root().join("a")).await.unwrap(), b"first");
            assert_eq!(tokio::fs::read(storage.root().join("b")).await.unwrap(), b"second");
            client.shutdown().await.unwrap();
            task.await.unwrap().unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn invalid_version_sends_error_response_with_request_id() {
        timeout(Duration::from_secs(5), async {
            let dir = TestDirectory::new();
            let storage = Storage::new(dir.0.join("storage"));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (server, addr) = listener.accept().await.unwrap();
            let task = tokio::spawn(Connection::new(1, addr, server, storage).run());

            let mut header = [0_u8; HEADER_SIZE];
            header[..4].copy_from_slice(b"NCLD");
            header[4] = 2;
            header[5] = 1;
            header[8..12].copy_from_slice(&0x0102_0304_u32.to_be_bytes());
            header[12..].copy_from_slice(&11_u64.to_be_bytes());
            client.write_all(&header).await.unwrap();

            let (request_id, status, message) = read_response(&mut client).await;
            assert_eq!(request_id, 0x0102_0304);
            assert_eq!(status, 9);
            assert_eq!(message, "unsupported version");
            assert!(task.await.unwrap().is_err());
        }).await.unwrap();
    }
}
