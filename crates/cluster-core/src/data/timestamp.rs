use jiff::{
    Timestamp,
    fmt::temporal::{DateTimeParser, DateTimePrinter},
    tz::Offset,
};

/// Parse a Kubernetes RFC 3339 timestamp as an instant.
pub fn parse_rfc3339(input: &str) -> Option<Timestamp> {
    parse_rfc3339_with_offset(input).map(|(timestamp, _)| timestamp)
}

/// Also retain the supplied offset for displays that use the source wall time.
pub fn parse_rfc3339_with_offset(input: &str) -> Option<(Timestamp, Offset)> {
    // Jiff's temporal parser also accepts ISO 8601 forms such as omitted
    // seconds and RFC 9557 zone annotations. Preserve the RFC 3339 boundary.
    let (base, suffix) = input.as_bytes().split_at_checked(19)?;
    if !matches!(base, [.., b':', _, _, b':', _, _])
        || base[4] != b'-'
        || base[7] != b'-'
        || !matches!(base[10], b'T' | b't' | b' ')
    {
        return None;
    }
    let (fraction, offset) = if let Some(fraction) = suffix.strip_prefix(b".") {
        let len = fraction.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if len == 0 {
            return None;
        }
        fraction.split_at(len)
    } else {
        (&[][..], suffix)
    };
    if !matches!(
        offset,
        [b'Z' | b'z'] | [b'+' | b'-', b'0'..=b'2', b'0'..=b'9', b':', b'0'..=b'5', b'0'..=b'9']
    ) || matches!(offset, [_, b'2', b'4'..=b'9', ..])
    {
        return None;
    }

    const PARSER: DateTimeParser = DateTimeParser::new();
    let truncated;
    let input = if fraction.len() > 9 {
        // Keep nanosecond precision for RFC 3339 inputs with more digits.
        truncated = format!("{}{}", &input[..29], &input[20 + fraction.len()..]);
        truncated.as_str()
    } else {
        input
    };
    let pieces = PARSER.parse_pieces(input).ok()?;
    let offset = pieces.to_numeric_offset()?;
    let civil = pieces.date().to_datetime(pieces.time()?);
    Some((offset.to_timestamp(civil).ok()?, offset))
}

/// Whole Unix seconds, rounding down on either side of the epoch.
pub fn unix_seconds(timestamp: Timestamp) -> i64 {
    timestamp.as_second() - i64::from(timestamp.subsec_nanosecond() < 0)
}

pub(super) fn utc_now_rfc3339() -> String {
    let timestamp = Timestamp::now();
    let nanos = timestamp.subsec_nanosecond();
    let precision = if nanos == 0 {
        0
    } else if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    };
    DateTimePrinter::new()
        .precision(Some(precision))
        .timestamp_with_offset_to_string(&timestamp, Offset::UTC)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fractional_seconds_and_preserves_the_source_offset() {
        let (timestamp, source_offset) =
            parse_rfc3339_with_offset("2026-01-01T08:23:45.123456789123+05:30").unwrap();
        assert_eq!(timestamp.to_string(), "2026-01-01T02:53:45.123456789Z");
        assert_eq!(source_offset.to_string(), "+05:30");
    }

    #[test]
    fn rejects_non_rfc3339_temporal_forms() {
        for input in [
            "2026-01-01T08:23Z",
            "2026-01-01T08:23:45",
            "2026-01-01T08:23:45Z[UTC]",
            "2026-01-01T08:23:45+24:00",
        ] {
            assert_eq!(parse_rfc3339(input), None, "{input}");
        }
    }

    #[test]
    fn converts_pre_epoch_fractions_to_whole_unix_seconds() {
        let timestamp = parse_rfc3339("1969-12-31T23:59:59.9Z").unwrap();
        assert_eq!(unix_seconds(timestamp), -1);
    }
}
