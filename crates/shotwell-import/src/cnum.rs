//! Exact re-implementations of the C / GLib number parsers Shotwell relies on.
//!
//! Shotwell never validates the numbers it stores as text; it reads them back with
//! `g_ascii_strtod` (Vala `double.parse`), `atoi` (Vala `int.parse`), `g_ascii_strtoll`
//! (Vala `int64.parse`) and `sscanf`. The importer must read the same values Shotwell
//! displays, including the quirks: `g_ascii_strtod("4,77419")` is `4`, because the parser
//! stops at the first character that cannot continue a number.

/// Result of a prefix parse: the value and how many bytes of the input were consumed.
///
/// `consumed == 0` means no conversion was performed (the C functions then return 0).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Parsed<T> {
    /// Converted value (0 when nothing was converted).
    pub value: T,
    /// Number of input bytes consumed, including leading whitespace and sign.
    pub consumed: usize,
}

impl<T> Parsed<T> {
    /// True when the whole input, apart from trailing ASCII whitespace, was consumed and
    /// at least one character formed the number.
    pub fn is_complete(&self, input: &str) -> bool {
        self.consumed > 0
            && input
                .as_bytes()
                .get(self.consumed..)
                .is_some_and(|rest| rest.iter().all(|&b| is_c_space(b)))
    }
}

/// `isspace` in the C locale (and `g_ascii_isspace`).
pub(crate) fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `g_ascii_isspace`: like C `isspace` but without vertical tab (0x0b). Used by GKeyFile
/// and `g_strstrip`.
pub(crate) fn is_glib_space_char(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{0c}' | '\r')
}

fn skip_space(bytes: &[u8], mut pos: usize) -> usize {
    while bytes.get(pos).is_some_and(|&b| is_c_space(b)) {
        pos += 1;
    }
    pos
}

fn starts_with_ci(bytes: &[u8], pos: usize, word: &[u8]) -> bool {
    bytes
        .get(pos..pos + word.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(word))
}

/// `g_ascii_strtod`: `strtod` with C-locale semantics.
///
/// Accepts leading whitespace, an optional sign, decimal floats with an optional exponent,
/// hexadecimal floats (`0x1.8p3`), `inf`/`infinity` and `nan`/`nan(chars)`, all
/// case-insensitive, and stops at the first byte that cannot extend the number. Overflow
/// yields ±infinity, underflow ±0 or a subnormal, exactly as glibc does (decimal input is
/// converted with correct rounding by `str::parse::<f64>`, as glibc's `strtod` is).
pub fn ascii_strtod(input: &str) -> Parsed<f64> {
    let bytes = input.as_bytes();
    let none = Parsed {
        value: 0.0,
        consumed: 0,
    };
    let mut pos = skip_space(bytes, 0);
    let mut negative = false;
    if let Some(&sign @ (b'+' | b'-')) = bytes.get(pos) {
        negative = sign == b'-';
        pos += 1;
    }
    let sign = |v: f64| if negative { -v } else { v };

    if starts_with_ci(bytes, pos, b"inf") {
        let len = if starts_with_ci(bytes, pos, b"infinity") {
            8
        } else {
            3
        };
        return Parsed {
            value: sign(f64::INFINITY),
            consumed: pos + len,
        };
    }
    if starts_with_ci(bytes, pos, b"nan") {
        let mut end = pos + 3;
        if bytes.get(end) == Some(&b'(') {
            let mut probe = end + 1;
            while bytes
                .get(probe)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                probe += 1;
            }
            if bytes.get(probe) == Some(&b')') {
                end = probe + 1;
            }
        }
        return Parsed {
            value: sign(f64::NAN),
            consumed: end,
        };
    }

    if bytes.get(pos) == Some(&b'0') && matches!(bytes.get(pos + 1), Some(b'x' | b'X')) {
        let digits_start = pos + 2;
        let has_hex = bytes.get(digits_start).is_some_and(u8::is_ascii_hexdigit)
            || (bytes.get(digits_start) == Some(&b'.')
                && bytes
                    .get(digits_start + 1)
                    .is_some_and(u8::is_ascii_hexdigit));
        if has_hex {
            let (value, end) = parse_hex_float(bytes, digits_start);
            return Parsed {
                value: sign(value),
                consumed: end,
            };
        }
        // "0x" without hex digits: only the "0" is a number.
        return Parsed {
            value: sign(0.0),
            consumed: pos + 1,
        };
    }

    let mant_start = pos;
    let mut digits = 0usize;
    while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
        pos += 1;
        digits += 1;
    }
    if bytes.get(pos) == Some(&b'.') {
        let mut frac = pos + 1;
        while bytes.get(frac).is_some_and(u8::is_ascii_digit) {
            frac += 1;
            digits += 1;
        }
        if digits > 0 {
            pos = frac;
        }
    }
    if digits == 0 {
        return none;
    }
    if matches!(bytes.get(pos), Some(b'e' | b'E')) {
        let mut exp = pos + 1;
        if matches!(bytes.get(exp), Some(b'+' | b'-')) {
            exp += 1;
        }
        if bytes.get(exp).is_some_and(u8::is_ascii_digit) {
            while bytes.get(exp).is_some_and(u8::is_ascii_digit) {
                exp += 1;
            }
            pos = exp;
        }
    }
    let Some(text) = input.get(mant_start..pos) else {
        return none;
    };
    match text.parse::<f64>() {
        Ok(v) => Parsed {
            value: sign(v),
            consumed: pos,
        },
        // Unreachable for the grammar accepted above; behave like "no conversion".
        Err(_) => none,
    }
}

/// Parses the hexadecimal float that starts at `start` (just after `0x`), returning the
/// correctly rounded magnitude and the end offset.
fn parse_hex_float(bytes: &[u8], start: usize) -> (f64, usize) {
    let mut pos = start;
    let mut mant: u64 = 0;
    let mut sticky = false;
    let mut exp2: i64 = 0;
    let mut seen_point = false;
    loop {
        match bytes.get(pos) {
            Some(&b) if b.is_ascii_hexdigit() => {
                let d = u64::from(hex_value(b));
                if mant >> 60 == 0 {
                    mant = (mant << 4) | d;
                    if seen_point {
                        exp2 -= 4;
                    }
                } else {
                    sticky |= d != 0;
                    if !seen_point {
                        exp2 += 4;
                    }
                }
                pos += 1;
            }
            Some(b'.') if !seen_point => {
                seen_point = true;
                pos += 1;
            }
            _ => break,
        }
    }
    if matches!(bytes.get(pos), Some(b'p' | b'P')) {
        let mut p = pos + 1;
        let mut neg = false;
        if let Some(&s @ (b'+' | b'-')) = bytes.get(p) {
            neg = s == b'-';
            p += 1;
        }
        if bytes.get(p).is_some_and(u8::is_ascii_digit) {
            let mut e: i64 = 0;
            while let Some(&b) = bytes.get(p).filter(|b| b.is_ascii_digit()) {
                e = (e * 10 + i64::from(b - b'0')).min(1_000_000);
                p += 1;
            }
            exp2 += if neg { -e } else { e };
            pos = p;
        }
    }
    (round_binary(mant, sticky, exp2), pos)
}

fn hex_value(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// Rounds `mant * 2^exp2` (plus a sticky bit below `mant`) to the nearest double, ties to
/// even, honouring the subnormal range.
fn round_binary(mant: u64, sticky: bool, exp2: i64) -> f64 {
    if mant == 0 {
        return 0.0;
    }
    let bits = i64::from(64 - mant.leading_zeros());
    let msb_exp = exp2 + bits - 1;
    if msb_exp > 1023 {
        return f64::INFINITY;
    }
    let lsb_exp = (msb_exp - 52).max(-1074);
    let shift = lsb_exp - exp2;
    let m = u128::from(mant);
    let q: u128 = if shift <= 0 {
        // Fewer than 53 significant bits: exact.
        m << shift.unsigned_abs().min(64)
    } else if shift >= 128 {
        0
    } else {
        let q = m >> shift;
        let rem = m & ((1u128 << shift) - 1);
        let half = 1u128 << (shift - 1);
        let round_up = rem > half || (rem == half && (sticky || q & 1 == 1));
        q + u128::from(round_up)
    };
    // q < 2^54, so the conversion is exact.
    #[allow(clippy::cast_precision_loss)]
    let qf = q as f64;
    ldexp(qf, lsb_exp)
}

fn pow2(e: i64) -> f64 {
    // e is kept within the normal exponent range by the caller.
    let biased = u64::try_from(e + 1023).unwrap_or(0);
    f64::from_bits(biased << 52)
}

fn ldexp(mut x: f64, mut e: i64) -> f64 {
    while e > 1000 {
        x *= pow2(1000);
        e -= 1000;
    }
    while e < -1000 {
        x *= pow2(-1000);
        e += 1000;
    }
    x * pow2(e)
}

/// `strtol(s, NULL, 10)` / `g_ascii_strtoll(s, NULL, 10)` on LP64: leading whitespace,
/// optional sign, decimal digits; saturates at the `i64` range on overflow.
pub fn ascii_strtoll(input: &str) -> Parsed<i64> {
    let bytes = input.as_bytes();
    let mut pos = skip_space(bytes, 0);
    let mut negative = false;
    if let Some(&sign @ (b'+' | b'-')) = bytes.get(pos) {
        negative = sign == b'-';
        pos += 1;
    }
    let digits_start = pos;
    // Accumulate as a negative number so i64::MIN is representable.
    let mut acc: i64 = 0;
    let mut overflow = false;
    while let Some(&b) = bytes.get(pos).filter(|b| b.is_ascii_digit()) {
        let d = i64::from(b - b'0');
        match acc.checked_mul(10).and_then(|v| v.checked_sub(d)) {
            Some(v) => acc = v,
            None => overflow = true,
        }
        pos += 1;
    }
    if pos == digits_start {
        return Parsed {
            value: 0,
            consumed: 0,
        };
    }
    let value = if overflow {
        if negative { i64::MIN } else { i64::MAX }
    } else if negative {
        acc
    } else {
        acc.checked_neg().unwrap_or(i64::MAX)
    };
    Parsed {
        value,
        consumed: pos,
    }
}

/// glibc `atoi`: `(int) strtol(s, NULL, 10)`, i.e. a saturating 64-bit parse truncated to
/// 32 bits.
pub fn c_atoi(input: &str) -> Parsed<i32> {
    let p = ascii_strtoll(input);
    // Truncation is exactly what the C cast does.
    #[allow(clippy::cast_possible_truncation)]
    let value = p.value as i32;
    Parsed {
        value,
        consumed: p.consumed,
    }
}

/// One `%d` conversion of `sscanf`: skips whitespace, then needs at least one digit.
fn scan_int(bytes: &[u8], pos: usize) -> Option<(i32, usize)> {
    let rest = std::str::from_utf8(bytes.get(pos..)?).ok()?;
    let p = c_atoi(rest);
    (p.consumed > 0).then_some((p.value, pos + p.consumed))
}

/// `sscanf(value, "(%d, %d)", &x, &y) == 2` — the encoding of a red-eye centre
/// (`KeyValueMap.get_point`). Returns `None` when fewer than two conversions succeed.
pub fn scan_point(input: &str) -> Option<(i32, i32)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'(') {
        return None;
    }
    let (x, pos) = scan_int(bytes, 1)?;
    if bytes.get(pos) != Some(&b',') {
        return None;
    }
    let pos = skip_space(bytes, pos + 1);
    let (y, _) = scan_int(bytes, pos)?;
    Some((x, y))
}

/// `ExpansionTransformation.from_string`: `g_strcanon(s, "0123456789. ", ' ')`, strip,
/// then `sscanf("%d %d")`. `{ 0, 225 }` yields `(0, 225)`. Returns `None` when fewer than
/// two integers are found (Shotwell asserts in that case).
pub fn scan_expansion(input: &str) -> Option<(i32, i32)> {
    let canon: Vec<u8> = input
        .bytes()
        .map(|b| {
            if b.is_ascii_digit() || b == b'.' || b == b' ' {
                b
            } else {
                b' '
            }
        })
        .collect();
    let start = skip_space(&canon, 0);
    let (low, pos) = scan_int(&canon, start)?;
    let pos = skip_space(&canon, pos);
    let (high, _) = scan_int(&canon, pos)?;
    Some((low, high))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strtod(s: &str) -> (f64, usize) {
        let p = ascii_strtod(s);
        (p.value, p.consumed)
    }

    #[test]
    fn strtod_plain_decimals() {
        assert_eq!(strtod("4.77419"), (4.77419, 7));
        assert_eq!(strtod("-0.5"), (-0.5, 4));
        assert_eq!(strtod("+12"), (12.0, 3));
        assert_eq!(strtod(".5"), (0.5, 2));
        assert_eq!(strtod("5."), (5.0, 2));
        assert_eq!(strtod("  \t\n7.25xyz"), (7.25, 8));
        assert_eq!(strtod("1e3"), (1000.0, 3));
        assert_eq!(strtod("1E-2"), (0.01, 4));
        assert_eq!(strtod("2.5e+1"), (25.0, 6));
    }

    #[test]
    fn strtod_locale_comma_stops_parse() {
        // The Shotwell quirk: legacy rows were written with a locale decimal comma.
        assert_eq!(strtod("4,77419"), (4.0, 1));
        assert_eq!(strtod("-0,25"), (-0.0, 2));
        assert!(strtod("-0,25").0.is_sign_negative());
        assert_eq!(strtod("0,5"), (0.0, 1));
        assert!(!ascii_strtod("4,77419").is_complete("4,77419"));
        assert!(ascii_strtod("4.77419 ").is_complete("4.77419 "));
    }

    #[test]
    fn strtod_incomplete_exponent_and_point() {
        assert_eq!(strtod("1e"), (1.0, 1));
        assert_eq!(strtod("1e+"), (1.0, 1));
        assert_eq!(strtod("1.5E-x"), (1.5, 3));
        assert_eq!(strtod("."), (0.0, 0));
        assert_eq!(strtod("-."), (0.0, 0));
        assert_eq!(strtod(""), (0.0, 0));
        assert_eq!(strtod("   "), (0.0, 0));
        assert_eq!(strtod("abc"), (0.0, 0));
        assert_eq!(strtod("+-1"), (0.0, 0));
        assert_eq!(strtod("1.2.3"), (1.2, 3));
    }

    #[test]
    fn strtod_special_values() {
        assert_eq!(strtod("inf"), (f64::INFINITY, 3));
        assert_eq!(strtod("-Infinity!"), (f64::NEG_INFINITY, 9));
        assert_eq!(strtod("INFINIT"), (f64::INFINITY, 3));
        let (n, c) = strtod("nan(123)x");
        assert!(n.is_nan());
        assert_eq!(c, 8);
        let (n, c) = strtod("NaN(12");
        assert!(n.is_nan());
        assert_eq!(c, 3);
        assert_eq!(strtod("1e400"), (f64::INFINITY, 5));
        assert_eq!(strtod("-1e400"), (f64::NEG_INFINITY, 6));
        assert_eq!(strtod("1e-400"), (0.0, 6));
        assert_eq!(strtod("4.9406564584124654e-324"), (f64::from_bits(1), 23));
    }

    #[test]
    fn strtod_correct_rounding() {
        assert_eq!(strtod("0.1").0.to_bits(), 0.1f64.to_bits());
        assert_eq!(
            strtod("2.2250738585072011e-308").0.to_bits(),
            "2.2250738585072011e-308"
                .parse::<f64>()
                .unwrap_or(0.0)
                .to_bits()
        );
        assert_eq!(strtod("9007199254740993").0, 9_007_199_254_740_992.0);
    }

    #[test]
    fn strtod_hex_floats() {
        assert_eq!(strtod("0x10"), (16.0, 4));
        assert_eq!(strtod("0x1.8p3"), (12.0, 7));
        assert_eq!(strtod("-0X.8"), (-0.5, 5));
        assert_eq!(strtod("0x1p-2"), (0.25, 6));
        assert_eq!(strtod("0x1p"), (1.0, 3));
        assert_eq!(strtod("0x"), (0.0, 1));
        assert_eq!(strtod("0xg"), (0.0, 1));
        assert_eq!(strtod("0x1p-1074"), (f64::from_bits(1), 9));
        assert_eq!(strtod("0x1p-1075"), (0.0, 9));
        assert_eq!(strtod("0x1.8p-1074"), (f64::from_bits(2), 11));
        assert_eq!(strtod("0x1p1024"), (f64::INFINITY, 8));
        // 2^53 + 1 rounds to even (2^53); 2^53 + 3 rounds up to 2^53 + 4.
        assert_eq!(strtod("0x20000000000001").0, 9_007_199_254_740_992.0);
        assert_eq!(strtod("0x20000000000003").0, 9_007_199_254_740_996.0);
        // 2^104 + 2^51 is an exact tie (ulp 2^52) and would round to even (down); the
        // trailing 1 lies beyond the 16 kept digits and must still round it up.
        let tie_plus = format!("0x1{}8{}1", "0".repeat(13), "0".repeat(11));
        assert_eq!(strtod(&tie_plus).0, 2f64.powi(104) + 2f64.powi(52));
        let tie = format!("0x1{}8{}0", "0".repeat(13), "0".repeat(11));
        assert_eq!(strtod(&tie).0, 2f64.powi(104));
    }

    #[test]
    fn strtoll_and_atoi() {
        assert_eq!(
            ascii_strtoll(" 42abc"),
            Parsed {
                value: 42,
                consumed: 3
            }
        );
        assert_eq!(
            ascii_strtoll("-17"),
            Parsed {
                value: -17,
                consumed: 3
            }
        );
        assert_eq!(
            ascii_strtoll("x"),
            Parsed {
                value: 0,
                consumed: 0
            }
        );
        assert_eq!(
            ascii_strtoll("-"),
            Parsed {
                value: 0,
                consumed: 0
            }
        );
        assert_eq!(ascii_strtoll("99999999999999999999").value, i64::MAX);
        assert_eq!(ascii_strtoll("-99999999999999999999").value, i64::MIN);
        assert_eq!(ascii_strtoll("-9223372036854775808").value, i64::MIN);
        assert_eq!(c_atoi("12.9").value, 12);
        assert_eq!(c_atoi("4,77").value, 4);
        assert_eq!(c_atoi("4294967297").value, 1);
        assert_eq!(c_atoi("").consumed, 0);
    }

    #[test]
    fn point_scanning() {
        assert_eq!(scan_point("(1735, 1201)"), Some((1735, 1201)));
        assert_eq!(scan_point("(1735,1201)"), Some((1735, 1201)));
        assert_eq!(scan_point("( -3,\t 4"), Some((-3, 4)));
        assert_eq!(scan_point(" (1, 2)"), None);
        assert_eq!(scan_point("(1 , 2)"), None);
        assert_eq!(scan_point("(1, x)"), None);
        assert_eq!(scan_point("1, 2"), None);
    }

    #[test]
    fn expansion_scanning() {
        assert_eq!(scan_expansion("{ 0, 225 }"), Some((0, 225)));
        assert_eq!(scan_expansion("{ 12, 255 }"), Some((12, 255)));
        assert_eq!(scan_expansion("{ -5, 255 }"), Some((5, 255)));
        assert_eq!(scan_expansion("{ 1.5, 255 }"), None);
        assert_eq!(scan_expansion("{ 7 }"), None);
        assert_eq!(scan_expansion("-"), None);
    }
}
