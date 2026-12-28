//! Output numbering is independent of yt-dlp's source playlist index.
//! Source indexes must remain unchanged for selection and retries.

const MAX_NUMBER: u32 = 999_999;

pub fn parse_start(value: &str) -> Result<u32, String> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("Enter a whole starting number between 1 and 999999.".into());
    }
    let start = value.parse::<u32>().map_err(|_| "Starting number is too large.".to_owned())?;
    if !(1..=MAX_NUMBER).contains(&start) {
        return Err("Enter a whole starting number between 1 and 999999.".into());
    }
    Ok(start)
}

/// Ordinal is zero-based in the selected output sequence.
pub fn number_at(start: u32, ordinal: usize) -> Result<u32, String> {
    if !(1..=MAX_NUMBER).contains(&start) {
        return Err("Invalid playlist starting number.".into());
    }
    let offset = u32::try_from(ordinal).map_err(|_| "Playlist number is too large.".to_owned())?;
    start
        .checked_add(offset)
        .filter(|number| *number <= MAX_NUMBER)
        .ok_or_else(|| "Playlist numbering exceeds 999999.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_start_and_number_boundaries() {
        assert_eq!(parse_start(" 0042 ").unwrap(), 42);
        for value in ["", "0", "-1", "+1", "1.5", "1000000", "99999999999999999", "１２"] {
            assert!(parse_start(value).is_err(), "{value}");
        }
        assert_eq!(number_at(42, 0).unwrap(), 42);
        assert_eq!(number_at(42, 2).unwrap(), 44);
        assert_eq!(number_at(MAX_NUMBER, 0).unwrap(), MAX_NUMBER);
        assert!(number_at(MAX_NUMBER, 1).is_err());
        assert!(number_at(0, 0).is_err());
        assert!(number_at(1, usize::MAX).is_err());
    }
}
