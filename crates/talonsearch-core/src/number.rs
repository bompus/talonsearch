//! The one place where the text of a number becomes a float. Each comes out as what was written, or not at
//! all: a filter with another number can be the one of another customer's sync.

/// Whole numbers from here on can have no float of their own.
const EXACT: f64 = 9_007_199_254_740_992.0;
/// Smaller floats are what was written, and too small for a moment.
const DOUBTFUL: f64 = 1e8;

/// What the text of a number says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Read {
    Is(f64),
    /// Its float is another number.
    Changes,
    NoNumber,
}

/// Reads a whole number, or one with decimals or an exponent. Decimals are rounded to the nearest float,
/// as everywhere, but no number becomes another whole one.
pub(crate) fn read(text: &str) -> Read {
    let Some(float) = float_of(text) else { return Read::NoNumber };
    if float.abs() < EXACT {
        return Read::Is(float);
    }
    let written = digits_of(text);
    let is_whole = !text.contains(['.', 'e', 'E']);
    // Programs write a float with an exponent or a decimal in its fewest digits, or with 17.
    let is_same = written == digits_of(&format!("{float:.0}"))
        || (!is_whole
            && (written == digits_of(&float.to_string())
                || written == digits_of(&format!("{float:.16e}"))));
    if is_same {
        Read::Is(float)
    } else {
        Read::Changes
    }
}

fn float_of(text: &str) -> Option<f64> {
    let is_number =
        text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E'));
    text.parse().ok().filter(|float: &f64| is_number && float.is_finite())
}

/// The digits without the zeros around them, and the power of ten of the last one: 12345 and -2 for
/// `123.4500`. Without the sign.
fn digits_of(number: &str) -> Option<(String, i64)> {
    let (digits, exponent) = number.split_once(['e', 'E']).unwrap_or((number, "0"));
    let (whole, decimals) = digits.split_once('.').unwrap_or((digits, ""));
    let all = [whole.trim_start_matches(['-', '+']), decimals].concat();
    let kept = all.trim_end_matches('0');
    let power = (all.len() - kept.len()) as i64 - decimals.len() as i64;
    Some((kept.trim_start_matches('0').to_owned(), exponent.parse::<i64>().ok()? + power))
}

/// A number of seconds or milliseconds since 1970 as milliseconds, by its digits. What is finer is cut off.
///
/// Numbers from 1e11 on are taken for milliseconds, and smaller ones for seconds. As seconds it is the year
/// 5138, as milliseconds March 1973, so both reach from March 1973 to 5138. A year, a day as 20260101, a
/// time in microseconds, and 0 or -1 for no date are all outside.
pub(crate) fn epoch_ms(text: &str) -> Option<i64> {
    float_of(text).filter(|float| *float > 0.0)?;
    let (mut digits, power) = digits_of(text)?;
    let after = usize::try_from(digits.len() as i64 + power + 3).ok().filter(|len| *len < 19)?;
    digits.truncate(after);
    let thousandths = format!("{digits:0<after$}").parse::<i64>().ok()?;
    match thousandths {
        100_000_000_000..100_000_000_000_000 => Some(thousandths),
        100_000_000_000_000..100_000_000_000_000_000 => Some(thousandths / 1000),
        _ => None,
    }
}

/// Whether a float can have come from a number that is another one.
pub(crate) fn is_doubtful(float: f64) -> bool {
    float.abs() >= DOUBTFUL
}

/// Whether a number in JSON becomes another number, or another moment, once it is read.
pub(crate) fn changes(number: &str) -> bool {
    // These are kept as they are.
    if number.parse::<i64>().is_ok() || number.parse::<u64>().is_ok() {
        return false;
    }
    match read(number) {
        Read::Is(float) => is_doubtful(float) && epoch_ms(number) != epoch_ms(&float.to_string()),
        Read::Changes => true,
        Read::NoNumber => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_what_was_written_or_refused() {
        for (text, wanted) in [
            ("0", 0.0),
            ("-0.10", -0.1),
            ("9007199254740991", 9_007_199_254_740_991.0),
            ("9007199254740992.0", EXACT),
            ("-9223372036854775808", -(2f64.powi(63))),
            ("18446744073709551616", 2f64.powi(64)),
            ("170141183460469231731687303715884105728", 2f64.powi(127)),
            ("1.7014118346046923e38", 2f64.powi(127)),
            ("1.8446744073709552e+19", 2f64.powi(64)),
            ("18446744073709552000.0", 2f64.powi(64)),
            ("1e300", 1e300),
        ] {
            assert_eq!(read(text), Read::Is(wanted), "{text}");
        }
        for text in [
            "9007199254740993",
            "9007199254740993.0",
            "9007199254740991.7",
            "9.007199254740993e15",
            "9223372036854775807",
            "18446744073709551615",
            "18446744073709551617",
            "1.8446744073709551617e19",
            "12345678901234567890.5",
            "170141183460469231731687303715884105727",
            "170141183460469231731687303715884105729",
        ] {
            assert_eq!(read(text), Read::Changes, "{text}");
        }
        for text in ["", "-", ".", "1e999", "inf", "NaN", "1 2", "0x10", "2024-01-01"] {
            assert_eq!(read(text), Read::NoNumber, "{text}");
        }
    }

    #[test]
    fn a_moment_is_cut_off_and_never_rounded() {
        for (text, wanted) in [
            ("1704067199.999999999", Some(1_704_067_199_999)),
            ("1704067199.9995", Some(1_704_067_199_999)),
            ("1.704067199999999999e9", Some(1_704_067_199_999)),
            ("1704067199999.999999", Some(1_704_067_199_999)),
            ("17040672e2", Some(1_704_067_200_000)),
            ("1704067200.0005", Some(1_704_067_200_000)),
            ("99999999.9999999999", None),
            ("100000000", Some(100_000_000_000)),
            ("99999999999.9999", Some(99_999_999_999_999)),
            ("100000000000", Some(100_000_000_000)),
            ("99999999999999.9999", Some(99_999_999_999_999)),
            ("100000000000000", None),
            ("-1704067200", None),
            ("0", None),
            ("1e300", None),
            ("1e-300", None),
        ] {
            assert_eq!(epoch_ms(text), wanted, "{text}");
        }
    }
}
