use std::{
    io,
    net::SocketAddr,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use crate::{protocol::{
    Command, HEADER_SIZE, Header, decode_header,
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
                let upl_result=
                    upload::handle(&mut self.stream, header, &self.storage).await.map_err(|error| {
                       io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("Ошибка UPLOAD:{error:}")
                       )
                    }
                )?;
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
        let header =
            decode_header(&buffer).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Ошибка разбора заголовка: {error:?}"),
                )
            })?;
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
