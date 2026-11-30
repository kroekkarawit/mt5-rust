#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ciphertext length {0} is not a positive multiple of 16")]
    BadCipherLength(usize),
    #[error("frame too short: {0} bytes")]
    ShortFrame(usize),
    #[error("record too short: need {need} bytes at offset {at}, have {have}")]
    ShortRecord { at: usize, need: usize, have: usize },
    #[error("zlib: {0}")]
    Zlib(String),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;
