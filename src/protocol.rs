// Парсим заголовок на базе Nom
pub const HEADER_SIZE: usize = 20;
/// Версия протокола, которую сервер принимает и указывает в ответах.
pub const PROTOCOL_VERSION: u8 = 1;
/// Фиксированная часть тела UPLOAD: 8 байт размера файла и 2 байта длины имени.
pub const UPLOAD_PREFIX_SIZE: usize = 10;
/// Фиксированная часть тела RESPONSE: 2 байта статуса и 2 байта длины текста.
pub const RESPONSE_PREFIX_SIZE: usize = 4;
/// Максимальная длина текста ошибки в RESPONSE, байт UTF-8.
pub const MAX_RESPONSE_MESSAGE_BYTES: usize = 4096;
/// Лимит всего относительного пути с именем в байтах UTF-8, не в символах.
pub const MAX_RELATIVE_PATH_BYTES: usize = u16::MAX as usize;

use nom::{
    bytes::complete::tag,
    // verify — комбинатор nom: проверяет результат парсера по условию.
    // Пока не использую, т.к. собственная валидация через thiserror
    // позволяет возвращать более конкретные ошибки.
    // use nom::combinator::verify;
    number::complete::{
        be_u8,
        be_u16,
        be_u32,
        be_u64,
    },
    IResult,
    Parser,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum HeaderError {
    #[error("Некорректный формат заголовка")]
    InvalidFormat,

    #[error("Неподдерживаемая версия протокола: {0}")]
    UnsupportedVersion(u8),

    #[error("Неизвестная команда протокола: {0}")]
    UnsupportedCommand(u8),

    #[error("Неизвестный набор флагов: {0}")]
    UnsupportedFlagSet(u16),
}

#[derive(Debug, Clone)]
pub struct Header {
    version: u8,
    command: u8,
    flags: u16,
    request_id: u32,
    body_size: u64,
}

#[derive(Debug, Error)]
pub enum UploadPrefixError {
    #[error("Некорректный формат префикса UPLOAD")]
    InvalidFormat,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RelativePathLengthError {
    #[error("Относительный путь не должен быть пустым")]
    EmptyPath,
    #[error("Относительный путь слишком длинный: {0} байт")]
    PathTooLong(usize),
}

/// Проверяет только заявленную длину пути; UTF-8 и безопасность пути проверяются отдельно.
/// usize позволяет проверить превышение лимита без изменения сетевого формата:
/// при name_size: u16 значение больше текущего лимита по сети невозможно.
pub fn validate_relative_path_length(length: usize) -> Result<(), RelativePathLengthError> {
    if length == 0 {
        return Err(RelativePathLengthError::EmptyPath);
    }
    if length > MAX_RELATIVE_PATH_BYTES {
        return Err(RelativePathLengthError::PathTooLong(length));
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UploadBodySizeError {
    #[error("Переполнение размера тела UPLOAD")]
    SizeOverflow,
    #[error("Несовпадение размера тела UPLOAD: ожидаемый {expected}, заявленный {declared}")]
    SizeMismatch { expected: u64, declared: u64 },
}

/// Проверяет согласованность заявленных размеров, а не фактическую передачу файла.
/// Сложение в u64 с проверкой переполнения не позволяет принять обёрнутую сумму.
pub fn validate_upload_body_size(
    body_size: u64,
    name_size: u16,
    file_size: u64,
) -> Result<(), UploadBodySizeError> {
    let expected = (UPLOAD_PREFIX_SIZE as u64)
        .checked_add(u64::from(name_size))
        .and_then(|size| size.checked_add(file_size))
        .ok_or(UploadBodySizeError::SizeOverflow)?;
    if body_size != expected {
        return Err(UploadBodySizeError::SizeMismatch { expected, declared: body_size });
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UploadFileSizeError {
    #[error("Размер файла {file_size} байт превышает лимит {max_file_size} байт")]
    FileTooLarge { file_size: u64, max_file_size: u64 },
}

/// Проверяет размер содержимого без префикса и имени; лимит задаёт сервер,
/// а не бинарный формат протокола. Пустой файл и размер ровно на границе допустимы.
pub fn validate_upload_file_size(
    file_size: u64,
    max_file_size: u64,
) -> Result<(), UploadFileSizeError> {
    if file_size > max_file_size {
        return Err(UploadFileSizeError::FileTooLarge { file_size, max_file_size });
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UploadNameError {
    #[error("Имя файла не является корректным UTF-8")]
    InvalidUtf8,
}

/// Декодирует только UTF-8, переиспользуя буфер без копирования.
/// Длину проверяет обработчик до чтения; безопасность и нормализация пути здесь не проверяются.
/// Низкоуровневая ошибка преобразования остаётся внутри протокола.
pub fn decode_upload_name(bytes: Vec<u8>) -> Result<String, UploadNameError> {
    String::from_utf8(bytes).map_err(|_| UploadNameError::InvalidUtf8)
}

/// Разобранные поля префикса, а не полностью проверенные метаданные загрузки.
/// Допустимость размеров и согласованность с заголовком проверяются отдельно.
#[derive(Debug)]
pub struct UploadPrefix {
    file_size: u64,
    name_size: u16,
}

impl UploadPrefix {
    /// Размер содержимого файла без префикса и имени, в байтах.
    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    /// Длина имени в байтах, а не число символов UTF-8.
    pub fn name_size(&self) -> u16 {
        self.name_size
    }
}

/// Декодирует только бинарный формат; нулевые значения и лимиты здесь не проверяются.
/// Чтение из сети остаётся ответственностью обработчика UPLOAD.
pub fn decode_upload_prefix(
    input: &[u8; UPLOAD_PREFIX_SIZE],
) -> Result<UploadPrefix, UploadPrefixError> {
    let (remaining, prefix) = parse_upload_prefix(input)
        .map_err(|_| UploadPrefixError::InvalidFormat)?;

    // Декодер должен использовать весь фиксированный префикс, без остатка.
    if !remaining.is_empty() {
        return Err(UploadPrefixError::InvalidFormat);
    }

    Ok(prefix)
}

fn parse_upload_prefix(input: &[u8]) -> IResult<&[u8], UploadPrefix> {
    // В сетевом формате сначала идут 8 байт file_size, затем 2 байта name_size;
    // оба числа записаны старшим байтом вперёд (big-endian).
    let (input, file_size) = be_u64(input)?;
    let (input, name_size) = be_u16(input)?;
    Ok((input, UploadPrefix { file_size, name_size }))
}

/// Описание загружаемого файла без его содержимого.
/// Данные файла будут передаваться из сети в хранилище порциями,
/// поэтому размер этой структуры не зависит от размера файла.
#[derive(Debug)]
pub struct UploadMetadata {
    /// Размер только содержимого файла в байтах, без префикса и имени.
    file_size: u64,
    /// Имя из сообщения клиента; само наличие String не делает путь безопасным.
    file_name: String,
}

impl UploadMetadata {
    /// Собирает метаданные из уже разобранных значений.
    /// Проверки размеров и имени выполняются обработчиком и хранилищем,
    /// а не этим конструктором протокольных данных.
    pub(crate) fn new(file_size: u64, file_name: String) -> Self {
        Self {
            file_size,
            file_name,
        }
    }

    /// Размер содержимого, а не всего тела сообщения UPLOAD.
    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    /// Даёт доступ к имени без копирования строки и без возможности изменить её.
    pub fn file_name(&self) -> &str {
        &self.file_name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Клиент загружает файл на сервер.
    Upload,

    /// Клиент запрашивает скачивание файла с сервера.
    Download,

    /// Клиент запрашивает удаление файла на сервере.
    Delete,

    /// Клиент запрашивает информацию о файле.
    Stat,

    /// Ответ на ранее отправленный запрос.
    Response,

    /// Сервер передаёт клиенту запрошенный файл.
    FileData,
}

impl Command {
    pub fn code(self) -> u8 {
        match self {
            Command::Upload => 0x01,
            Command::Download => 0x02,
            Command::Delete => 0x03,
            Command::Stat => 0x04,
            Command::Response => 0x80,
            Command::FileData => 0x81,
        }
    }
}

impl TryFrom<u8> for Command {
    type Error = HeaderError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x01 => Ok(Command::Upload),                            //клиент → сервер
            0x02 => Ok(Command::Download),
            0x03 => Ok(Command::Delete),
            0x04 => Ok(Command::Stat),
            0x80 => Ok(Command::Response),
            0x81 => Ok(Command::FileData),
            other => Err(HeaderError::UnsupportedCommand(other)),
        }
    }
}

/// Числовой код статуса RESPONSE из раздела 4 protocol.MD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum ResponseStatus {
    Success = 0,
    UnknownCommand = 1,
    InvalidHeader = 2,
    InvalidFileName = 3,
    FileExists = 4,
    FileSystemError = 5,
    NotEnoughSpace = 6,
    TransferInterrupted = 7,
    AccessDenied = 8,
    UnsupportedVersion = 9,
}

impl ResponseStatus {
    pub fn code(self) -> u16 {
        self as u16
    }

    /// Короткий текст по умолчанию; программа ориентируется на code(), не на текст.
    pub fn message(self) -> &'static str {
        match self {
            ResponseStatus::Success => "OK",
            ResponseStatus::UnknownCommand => "unknown command",
            ResponseStatus::InvalidHeader => "invalid header",
            ResponseStatus::InvalidFileName => "invalid file name",
            ResponseStatus::FileExists => "file already exists",
            ResponseStatus::FileSystemError => "filesystem error",
            ResponseStatus::NotEnoughSpace => "not enough space",
            ResponseStatus::TransferInterrupted => "transfer interrupted",
            ResponseStatus::AccessDenied => "access denied",
            ResponseStatus::UnsupportedVersion => "unsupported version",
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ResponseError {
    #[error("Текст RESPONSE слишком длинный: {0} байт")]
    MessageTooLong(usize),
}

/// Подготовленное тело RESPONSE; сериализуется только в бинарный формат протокола.
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    status: ResponseStatus,
    message: String,
}

impl Response {
    pub fn new(status: ResponseStatus, message: impl Into<String>) -> Result<Self, ResponseError> {
        let message = message.into();
        // Проверяем лимит текста ошибки до сериализации в u16 и весь буфер ответа.
        if message.len() > MAX_RESPONSE_MESSAGE_BYTES {
            return Err(ResponseError::MessageTooLong(message.len()));
        }
        Ok(Self { status, message })
    }

    pub fn success() -> Self {
        Self::new(ResponseStatus::Success, ResponseStatus::Success.message())
            .expect("Текст успешного RESPONSE всегда в пределах лимита")
    }

    pub fn error(status: ResponseStatus) -> Self {
        Self::new(status, status.message())
            .expect("Текст ошибки RESPONSE всегда в пределах лимита")
    }

    pub fn status(&self) -> ResponseStatus {
        self.status
    }

    /// Возвращает полное сообщение: общий заголовок 20 байт и тело RESPONSE.
    pub fn encode(&self, request_id: u32) -> Vec<u8> {
        let message = self.message.as_bytes();
        let message_size = u16::try_from(message.len())
            .expect("Длина текста RESPONSE проверена при создании");
        let body_size = RESPONSE_PREFIX_SIZE as u64 + u64::from(message_size);
        let mut bytes = Vec::with_capacity(HEADER_SIZE + body_size as usize);
        bytes.extend_from_slice(b"NCLD");
        bytes.push(PROTOCOL_VERSION);
        bytes.push(Command::Response.code());
        bytes.extend_from_slice(&0_u16.to_be_bytes());
        bytes.extend_from_slice(&request_id.to_be_bytes());
        bytes.extend_from_slice(&body_size.to_be_bytes());
        bytes.extend_from_slice(&self.status.code().to_be_bytes());
        bytes.extend_from_slice(&message_size.to_be_bytes());
        bytes.extend_from_slice(message);
        bytes
    }
}

pub fn decode_header(
    input: &[u8; HEADER_SIZE],
) -> Result<Header, HeaderError> {
    // Парсим заголовок:
    let (remaining, header) = parse_header(input)
            .map_err(|_| HeaderError::InvalidFormat)?;

    // Выходим с ошибкой, если заголовок был недочитан парсером:
    if !remaining.is_empty() {
        return Err(HeaderError::InvalidFormat);
    }

    //Валидация заголовка
    header.validate()?;

    Ok(header)
}

fn parse_header(
    input: &[u8],
    ) -> IResult<&[u8],Header> {
    //1. Парсим магические байты "NCLD"
    let (input, _) = tag(&b"NCLD"[..]).parse(input)?;
    //2. Парсим и валидируем версию
    let (input, version) = be_u8(input)?;
    //3. Парсим и валидируем Header
    let (input, command) = be_u8(input)?;
    //4. Парсим и валидируем flags
    let (input, flags) = be_u16(input)?;
    //5. Парсим Request без валидации
    let (input, request_id) = be_u32(input)?;
    //6. Парсим и валидируем величину заголовка
    let (input, body_size) = be_u64(input)?;

    let local_header = Header{
        version,
        command,
        flags,
        request_id,
        body_size,
    };
    Ok((input,local_header))
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_RELATIVE_PATH_BYTES, MAX_RESPONSE_MESSAGE_BYTES, RESPONSE_PREFIX_SIZE,
        RelativePathLengthError, Response, ResponseError, ResponseStatus, UPLOAD_PREFIX_SIZE,
        decode_upload_prefix, parse_upload_prefix, validate_relative_path_length,
        UploadMetadata, UploadNameError, decode_upload_name,
        UploadBodySizeError, validate_upload_body_size,
        UploadFileSizeError, validate_upload_file_size,
    };

    #[test]
    fn upload_file_size_accepts_empty_file() {
        assert_eq!(validate_upload_file_size(0, 1024), Ok(()));
    }

    #[test]
    fn upload_file_size_accepts_below_limit() {
        assert_eq!(validate_upload_file_size(1023, 1024), Ok(()));
    }

    #[test]
    fn upload_file_size_accepts_limit() {
        assert_eq!(validate_upload_file_size(1024, 1024), Ok(()));
    }

    #[test]
    fn upload_file_size_rejects_above_limit() {
        assert_eq!(
            validate_upload_file_size(1025, 1024),
            Err(UploadFileSizeError::FileTooLarge { file_size: 1025, max_file_size: 1024 }),
        );
    }

    #[test]
    fn upload_file_size_rejects_max_value() {
        assert_eq!(
            validate_upload_file_size(u64::MAX, 1024),
            Err(UploadFileSizeError::FileTooLarge { file_size: u64::MAX, max_file_size: 1024 }),
        );
    }

    #[test]
    fn upload_body_size_accepts_empty_file() {
        assert_eq!(validate_upload_body_size(11, 1, 0), Ok(()));
    }

    #[test]
    fn upload_body_size_accepts_nonempty_file() {
        assert_eq!(validate_upload_body_size(1019, 9, 1000), Ok(()));
    }

    #[test]
    fn upload_body_size_rejects_smaller_body() {
        assert_eq!(
            validate_upload_body_size(10, 1, 0),
            Err(UploadBodySizeError::SizeMismatch { expected: 11, declared: 10 }),
        );
    }

    #[test]
    fn upload_body_size_rejects_larger_body() {
        assert_eq!(
            validate_upload_body_size(12, 1, 0),
            Err(UploadBodySizeError::SizeMismatch { expected: 11, declared: 12 }),
        );
    }

    #[test]
    fn upload_body_size_rejects_overflow() {
        let file_size = u64::MAX - UPLOAD_PREFIX_SIZE as u64;
        assert_eq!(
            validate_upload_body_size(0, 1, file_size),
            Err(UploadBodySizeError::SizeOverflow),
        );
    }

    #[test]
    fn upload_body_size_accepts_max_sum() {
        let file_size = u64::MAX - UPLOAD_PREFIX_SIZE as u64 - u64::from(u16::MAX);
        assert_eq!(validate_upload_body_size(u64::MAX, u16::MAX, file_size), Ok(()));
    }

    #[test]
    fn decode_upload_name_ascii() {
        assert_eq!(decode_upload_name(b"docs/a.txt".to_vec()).unwrap(), "docs/a.txt");
    }

    #[test]
    fn decode_upload_name_multibyte() {
        let path = "Документы/файл_😀.txt";
        assert_eq!(decode_upload_name(path.as_bytes().to_vec()).unwrap(), path);
    }

    #[test]
    fn decode_upload_name_rejects_invalid_utf8() {
        assert_eq!(decode_upload_name(vec![0xFF]), Err(UploadNameError::InvalidUtf8));
    }

    #[test]
    fn decode_upload_name_rejects_truncated_utf8() {
        assert_eq!(decode_upload_name(vec![0xE2, 0x82]), Err(UploadNameError::InvalidUtf8));
    }

    #[test]
    fn upload_metadata_preserves_size_and_path() {
        let path = "Документы/файл.txt";
        let name = decode_upload_name(path.as_bytes().to_vec()).unwrap();
        // Проверяем сохранность значений, а не допустимость размера файла.
        let metadata = UploadMetadata::new(u64::MAX, name);
        assert_eq!(metadata.file_size(), u64::MAX);
        assert_eq!(metadata.file_name(), path);
    }

    #[test]
    fn relative_path_length_rejects_zero() {
        assert_eq!(
            validate_relative_path_length(0),
            Err(RelativePathLengthError::EmptyPath),
        );
    }

    #[test]
    fn relative_path_length_accepts_one() {
        assert_eq!(validate_relative_path_length(1), Ok(()));
    }

    #[test]
    fn relative_path_length_accepts_max() {
        assert_eq!(MAX_RELATIVE_PATH_BYTES, 65535);
        assert_eq!(validate_relative_path_length(65535), Ok(()));
    }

    #[test]
    fn relative_path_length_rejects_above_max() {
        // Это проверка семантического валидатора, а не представимого значения u16.
        assert_eq!(
            validate_relative_path_length(65536),
            Err(RelativePathLengthError::PathTooLong(65536)),
        );
    }

    #[test]
    fn decode_mobile_upload_prefix() {
        let input = [0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let prefix = decode_upload_prefix(&input).unwrap();
        assert_eq!(prefix.file_size(), 0);
        assert_eq!(prefix.name_size(), 1);
    }

    #[test]
    fn decode_upload_prefix_big_endian() {
        let input = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let prefix = decode_upload_prefix(&input).unwrap();
        assert_eq!(prefix.file_size(), 0x0102030405060708);
        assert_eq!(prefix.name_size(), 0x090A);
    }

    #[test]
    fn decode_upload_prefix_max_values() {
        // Проверяем сохранность битов, а не разрешение загрузки таких размеров.
        let prefix = decode_upload_prefix(&[0xFF; UPLOAD_PREFIX_SIZE]).unwrap();
        assert_eq!(prefix.file_size(), u64::MAX);
        assert_eq!(prefix.name_size(), u16::MAX);
    }

    #[test]
    fn decode_upload_prefix_zero_name_size() {
        // Отклонение пустого имени относится к отдельной семантической валидации.
        let prefix = decode_upload_prefix(&[0; UPLOAD_PREFIX_SIZE]).unwrap();
        assert_eq!(prefix.file_size(), 0);
        assert_eq!(prefix.name_size(), 0);
    }

    #[test]
    fn parse_upload_prefix_rejects_truncated_input() {
        let input = [0; UPLOAD_PREFIX_SIZE];
        for length in 0..UPLOAD_PREFIX_SIZE {
            assert!(parse_upload_prefix(&input[..length]).is_err());
        }
    }

    #[test]
    fn parse_upload_prefix_consumes_all_bytes() {
        let input = [0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let (remaining, _) = parse_upload_prefix(&input).unwrap();
        assert!(remaining.is_empty());
    }

    #[test]
    fn response_success_encodes_protocol_message() {
        let response = Response::success();
        assert_eq!(response.status(), ResponseStatus::Success);
        assert_eq!(response.encode(17), vec![
            b'N', b'C', b'L', b'D', 1, 0x80, 0, 0,
            0, 0, 0, 17,
            0, 0, 0, 0, 0, 0, 0, 6,
            0, 0,
            0, 2,
            b'O', b'K',
        ]);
    }

    #[test]
    fn response_error_encodes_status_and_utf8_message() {
        let message = "файл уже существует";
        let response = Response::new(ResponseStatus::FileExists, message).unwrap();
        assert_eq!(response.status(), ResponseStatus::FileExists);
        let bytes = response.encode(0xAABB_CCDD);
        assert_eq!(&bytes[..4], b"NCLD");
        assert_eq!(bytes[4], 1);
        assert_eq!(bytes[5], 0x80);
        assert_eq!(&bytes[6..8], &[0, 0]);
        assert_eq!(&bytes[8..12], &[0xAA, 0xBB, 0xCC, 0xDD]);
        let body_size = u64::from_be_bytes(bytes[12..20].try_into().unwrap()) as usize;
        assert_eq!(body_size, RESPONSE_PREFIX_SIZE + message.len());
        assert_eq!(&bytes[20..22], &4_u16.to_be_bytes());
        assert_eq!(&bytes[22..24], &(message.len() as u16).to_be_bytes());
        assert_eq!(&bytes[24..], message.as_bytes());
        assert_eq!(bytes.len(), 20 + body_size);
    }

    #[test]
    fn response_rejects_message_above_limit() {
        let too_long = "a".repeat(MAX_RESPONSE_MESSAGE_BYTES + 1);
        assert_eq!(
            Response::new(ResponseStatus::InvalidHeader, too_long),
            Err(ResponseError::MessageTooLong(MAX_RESPONSE_MESSAGE_BYTES + 1)),
        );
        let at_limit = "a".repeat(MAX_RESPONSE_MESSAGE_BYTES);
        assert!(Response::new(ResponseStatus::InvalidHeader, at_limit).is_ok());
        assert_eq!(ResponseStatus::NotEnoughSpace.code(), 6);
        assert_eq!(ResponseStatus::UnsupportedVersion.code(), 9);
    }
}

// Реализация публичных методов-геттеров для безопасного доступа к приватным полям
impl Header {
    /// Возвращает версию протокола пакета
    pub fn version(&self) -> u8 {
        // Так как тип u8 реализует трейт Copy, значение просто копируется наружу
        self.version
    }

    /// Возвращает код команды (например, 1, 2, 80 или 81)
    pub fn command(&self) -> Command {
        Command::try_from(self.command)
            .expect("Header уже прошёл валидацию команды")
    }

    /// Возвращает битовые флаги пакета (уже прошедшие валидацию)
    pub fn flags(&self) -> u16 {
        self.flags
    }

    /// Возвращает уникальный идентификатор запроса клиента
    pub fn request_id(&self) -> u32 {
        self.request_id
    }

    /// Возвращает размер тела сообщения в байтах
    pub fn body_size(&self) -> u64 {
        self.body_size
    }

    ///Валидаторы для данных из заголовка:
    ///
    // Валидация Header
    pub fn validate(&self) -> Result<(), HeaderError> {
        //Валидация version
        if self.version != PROTOCOL_VERSION {
            return Err(
                HeaderError::UnsupportedVersion(self.version)
        );
        }

        // Валидация command
        Command::try_from(self.command)?;

        // Валидация flags
        if !(0..=7).contains(&self.flags){
            return Err(HeaderError::UnsupportedFlagSet (self.flags));
        };

    Ok(())
}
}
