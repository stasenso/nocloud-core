use tokio::{io::{self, AsyncReadExt}, net::TcpStream, stream};

use crate::protocol::Header;

const UPLOAD_PREFIX_SIZE: usize = 10;   //Размер префикса в UPLOAD
pub const MAX_RELATIVE_PATH_BYTES: usize = 128 * 1024;  //Размер пути с именем

struct UploadMetadata {
    path_size: u64,
    file_name: String,
}


pub async fn handle(stream: &mut TcpStream, header: Header) -> io::Result<()> {
    println!("Обработчик UPLOAD получил заголовок: {header:?}");

    let mut prefix_buffer = [0_u8; UPLOAD_PREFIX_SIZE];
    stream.read_exact(&mut buffer).await?;

    println!(
           "Получены {UPLOAD_PREFIX_SIZE} байт метаданных UPLOAD: {buffer:?}"
       );
    Ok(())
}

impl UploadMetadata {
    pub(crate) fn new(
        file_size: u64,
        relative_path: String,
    ) -> Self {
        Self {
            file_size,
            relative_path,
        }
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    pub fn relative_path(&self) -> &str {
        &self.relative_path
    }
}