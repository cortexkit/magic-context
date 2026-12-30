//! SQLite value conversions and read failures shared by the stores.

/// A store that gave no answer: it is busy, the disk failed, or the file
/// itself is damaged.
#[derive(Clone, Debug)]
pub struct StoreFault {
    pub why: String,
    /// SQLite found the file damaged. Every other fault may pass, so its read
    /// is worth trying again; this one gives the same each time.
    pub damaged: bool,
}

impl From<rusqlite::Error> for StoreFault {
    fn from(error: rusqlite::Error) -> Self {
        Self {
            damaged: sqlite_damage_code(&error).is_some(),
            why: error.to_string(),
        }
    }
}

/// SQLite's extended code, only when SQLite reports damage to the database.
pub fn sqlite_damage_code(error: &rusqlite::Error) -> Option<i32> {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    match error {
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(code.code, DatabaseCorrupt | NotADatabase) =>
        {
            Some(code.extended_code)
        }
        _ => None,
    }
}

impl std::fmt::Display for StoreFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

/// Whether `error` says the store could not answer, rather than that what it
/// holds is missing or of another type.
pub fn store_failed(error: &rusqlite::Error) -> bool {
    use rusqlite::Error;
    !matches!(
        error,
        Error::QueryReturnedNoRows
            | Error::InvalidColumnType(..)
            | Error::IntegralValueOutOfRange(..)
            | Error::FromSqlConversionFailure(..)
            | Error::Utf8Error(..)
    )
}

// SQLite INTEGER is signed; reject out-of-range values rather than changing
// their representation on disk.
pub fn bind_unsigned(
    value: impl TryInto<i64, Error = std::num::TryFromIntError>,
) -> rusqlite::Result<i64> {
    value
        .try_into()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn unsigned_column<T: TryFrom<i64>>(value: i64, index: usize) -> rusqlite::Result<T> {
    T::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

pub fn read_unsigned<T: TryFrom<i64>>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    unsigned_column(row.get(index)?, index)
}

pub fn read_optional_unsigned<T: TryFrom<i64>>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<T>> {
    row.get::<_, Option<i64>>(index)?
        .map(|value| unsigned_column(value, index))
        .transpose()
}
