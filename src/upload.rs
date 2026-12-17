use tokio::{io::{self, AsyncReadExt}, net::TcpStream};

use crate::protocol::Header;

const UPLOAD_PREFIX_SIZE: usize = 10;   //Размер префикса в UPLOAD
pub const MAX_RELATIVE_PATH_BYTES: usize = 128 * 1024;  //Размер пути с именем


pub async fn handle(stream: &mut TcpStream, header: Header) -> io::Result<()> {
    println!("Обработчик UPLOAD получил заголовок: {header:?}");

    // Поток стоит сразу после общего заголовка. Первые 10 байт тела —
    // размер файла (8 байт) и длина имени (2 байта); само имя пока не читаем.
    let mut prefix_buffer = [0_u8; UPLOAD_PREFIX_SIZE];
    // read_exact ждёт заполнения всего буфера, даже если TCP доставляет его
    // частями. При обрыве раньше 10 байт оператор ? вернёт ошибку вызывающему коду.
    stream.read_exact(&mut prefix_buffer).await?;

    println!(
           "Получены {UPLOAD_PREFIX_SIZE} байт метаданных UPLOAD: {prefix_buffer:?}"
       );
    // Пока это только чтение префикса, а не завершённая загрузка:
    // имя и содержимое файла остаются в потоке, ответ клиенту не отправляется.
    Ok(())
}
