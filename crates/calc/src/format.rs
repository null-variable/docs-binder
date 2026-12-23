//! Shows values the way number formats such as `#,##0.00;[Red]-0` ask for.

use model::grid::Value;

use crate::evaluate::{date, digits_15, rounded};

/// Excel allows 255 characters.
const MAX_LENGTH: usize = 1000;
const DAY: i64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Shown {
    pub text: String,
    /// 0xRRGGBB, when the format sets one.
    pub color: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Token {
    Literal(char),
    /// `0`, `#` or `?`
    Digit(char),
    Point,
    Comma,
    Percent,
    Slash,
    /// Whether a plus sign is shown.
    Exponent(bool),
    /// The value itself, `@`.
    Text,
    General,
    /// `y`, `m`, `d`, `h`, `s` or `a`, and how often it is repeated.
    Date(char, usize),
    /// Hours, minutes or seconds that go on past a day.
    Elapsed(char, usize),
    /// Whether it is short, `A/P`.
    HalfDay(bool),
}

#[derive(Default)]
struct Section {
    tokens: Vec<Token>,
    color: Option<u32>,
    condition: Option<(String, f64)>,
    is_korean: bool,
}

impl Section {
    fn has(&self, wanted: impl Fn(&Token) -> bool) -> bool {
        self.tokens.iter().any(wanted)
    }

    fn accepts(&self, n: f64) -> bool {
        let Some((operator, than)) = &self.condition else {
            return false;
        };
        match operator.as_str() {
            "<" => n < *than,
            "<=" => n <= *than,
            ">" => n > *than,
            ">=" => n >= *than,
            "=" => n == *than,
            _ => n != *than,
        }
    }

    /// Reads what is in brackets.
    fn bracket(&mut self, content: &str) {
        let lower = content.to_lowercase();
        let colors = [
            ("black", 0x000000),
            ("blue", 0x0000ff),
            ("cyan", 0x00ffff),
            ("green", 0x00ff00),
            ("magenta", 0xff00ff),
            ("red", 0xff0000),
            ("white", 0xffffff),
            ("yellow", 0xffff00),
        ];
        let first = lower.chars().next().unwrap_or(' ');
        if let Some((_, color)) = colors.iter().find(|(name, _)| *name == lower) {
            self.color = Some(*color);
        } else if let Some(currency) = content.strip_prefix('$') {
            let (sign, language) = currency.split_once('-').unwrap_or((currency, ""));
            self.tokens.extend(sign.chars().map(Token::Literal));
            let language = language.to_lowercase();
            self.is_korean |= language.ends_with("412") || language.starts_with("ko");
        } else if "hms".contains(first) && lower.chars().all(|c| c == first) {
            self.tokens.push(Token::Elapsed(first, lower.len()));
        } else if "<>=".contains(first) {
            let number = lower.trim_start_matches(['<', '>', '=']);
            let operator = &lower[..lower.len() - number.len()];
            if let Ok(than) = number.trim().parse() {
                self.condition = Some((operator.into(), than));
            }
        }
    }
}

fn sections(format: &str) -> Vec<Section> {
    let chars: Vec<char> = format.chars().collect();
    let starts = |i: usize, word: &str| {
        let mut rest = chars[i..].iter();
        word.chars()
            .all(|c| rest.next().is_some_and(|r| r.eq_ignore_ascii_case(&c)))
    };
    let mut all = vec![Section::default()];
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let Some(section) = all.last_mut() else {
            break;
        };
        let tokens = &mut section.tokens;
        let next = chars.get(i + 1).copied();
        i += 1;
        match c {
            ';' => all.push(Section::default()),
            '"' => {
                let text = chars[i..].iter().take_while(|c| **c != '"');
                let before = tokens.len();
                tokens.extend(text.map(|c| Token::Literal(*c)));
                i += tokens.len() - before + 1;
            }
            '\\' => {
                tokens.extend(next.map(Token::Literal));
                i += 1;
            }
            // Room as wide as the next character.
            '_' => {
                tokens.push(Token::Literal(' '));
                i += 1;
            }
            // shortcut: the cell is not filled up with the next character, do so when accounting formats look off
            '*' => i += 1,
            '[' => {
                let content: String = chars[i..].iter().take_while(|c| **c != ']').collect();
                i += content.chars().count() + 1;
                section.bracket(&content);
            }
            '0' | '#' | '?' => tokens.push(Token::Digit(c)),
            '.' => tokens.push(Token::Point),
            ',' => tokens.push(Token::Comma),
            '%' => tokens.push(Token::Percent),
            '/' => tokens.push(Token::Slash),
            '@' => tokens.push(Token::Text),
            'E' | 'e' if matches!(next, Some('+' | '-')) => {
                tokens.push(Token::Exponent(next == Some('+')));
                i += 1;
            }
            _ if starts(i - 1, "General") => {
                tokens.push(Token::General);
                i += "General".len() - 1;
            }
            _ if starts(i - 1, "AM/PM") => {
                tokens.push(Token::HalfDay(false));
                i += "AM/PM".len() - 1;
            }
            _ if starts(i - 1, "A/P") => {
                tokens.push(Token::HalfDay(true));
                i += "A/P".len() - 1;
            }
            _ if "ymdhsae".contains(c.to_ascii_lowercase()) => {
                let more = chars[i..].iter();
                let more = more.take_while(|m| m.eq_ignore_ascii_case(&c)).count();
                i += more;
                tokens.push(match c.to_ascii_lowercase() {
                    'e' => Token::Date('y', 4),
                    c => Token::Date(c, more + 1),
                });
            }
            c => tokens.push(Token::Literal(c)),
        }
    }
    all
}

fn starts_with_section(format: &str, wanted: impl Fn(&Token) -> bool) -> bool {
    format.len() <= MAX_LENGTH && sections(format).first().is_some_and(|s| s.has(wanted))
}

pub(crate) fn is_percent(format: &str) -> bool {
    starts_with_section(format, |t| *t == Token::Percent)
}

pub(crate) fn is_date(format: &str) -> bool {
    starts_with_section(format, |t| {
        matches!(t, Token::Date(..) | Token::Elapsed(..))
    })
}

/// The text of a cell with this value. `format` is empty for `General`.
pub fn show(value: &Value, format: &str, from_1904: bool) -> Shown {
    let plain = |text: String| Shown { text, color: None };
    let n = match value {
        Value::Empty => return Shown::default(),
        Value::Bool(b) => return plain(if *b { "TRUE" } else { "FALSE" }.into()),
        Value::Error(error) => return plain(error.to_string()),
        Value::Text(text) => {
            // Most text has no format, and most formats are for numbers.
            if !format.contains('@') {
                return plain(text.to_string());
            }
            let all = sections(format);
            let section = all.last().filter(|s| s.has(|t| *t == Token::Text));
            return section.map_or_else(
                || plain(text.to_string()),
                |section| Shown {
                    text: with_text(&section.tokens, text),
                    color: section.color,
                },
            );
        }
        Value::Number(n) => *n,
    };
    if format.is_empty() || format.len() > MAX_LENGTH {
        return plain(general(n));
    }
    let mut all = sections(format);
    // The last of several sections may be for text.
    if all.len() > 1 && all.last().is_some_and(|s| s.has(|t| *t == Token::Text)) {
        all.pop();
    }
    all.truncate(3);
    let has_conditions = all.iter().any(|s| s.condition.is_some());
    let i = if has_conditions {
        let found = all.iter().position(|s| s.accepts(n));
        found.unwrap_or(all.len() - 1)
    } else {
        match all.len() {
            2.. if n < 0. => 1,
            3 if n == 0. => 2,
            _ => 0,
        }
    };
    let section = &all[i];
    // A section for negative numbers has a sign of its own if it wants one.
    let is_signed = n < 0. && (has_conditions || i == 0);
    let n = if is_signed { n } else { n.abs() };
    Shown {
        text: with_number(section, n, from_1904),
        color: section.color,
    }
}

fn with_text(tokens: &[Token], text: &str) -> String {
    let mut out = String::new();
    for token in tokens {
        match token {
            Token::Text | Token::General => out += text,
            Token::Literal(c) => out.push(*c),
            _ => {}
        }
    }
    out
}

fn with_number(section: &Section, n: f64, from_1904: bool) -> String {
    let tokens = &section.tokens;
    if section.has(|t| matches!(t, Token::Date(..) | Token::Elapsed(..))) {
        return with_date(section, n, from_1904).unwrap_or_else(|| "########".into());
    }
    let has_digits = section.has(|t| matches!(t, Token::Digit(_)));
    // shortcut: fractions such as `# ?/?` are shown with a point, work them out when a workbook uses them
    let is_fraction = has_digits && section.has(|t| *t == Token::Slash);
    if is_fraction || section.has(|t| matches!(t, Token::Text | Token::General)) {
        let sign = if n < 0. { "-" } else { "" };
        let text = general(n.abs());
        if is_fraction {
            return format!("{sign}{text}");
        }
        return sign.to_owned() + &with_text(tokens, &text);
    }
    digits(tokens, n)
}

/// At most 11 characters, as in a cell of the usual width.
fn general(n: f64) -> String {
    let size = n.abs();
    if size == 0. {
        return "0".into();
    }
    let trimmed = |text: String| match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.').to_owned(),
        false => text,
    };
    let whole = if size < 1. {
        1
    } else {
        size.log10() as usize + 1
    };
    let decimals = 10usize.saturating_sub(whole);
    let short = rounded(n, decimals as f64, f64::round);
    let is_small = size < 1e-4 && digits_15(n) != short;
    if size < 1e11 && !is_small {
        return trimmed(format!("{short:.decimals$}"));
    }
    let text = format!("{n:.5e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    format!("{}E{exponent:+03}", trimmed(mantissa.into()))
}

fn digits(tokens: &[Token], n: f64) -> String {
    let is_digit = |t: &Token| matches!(t, Token::Digit(_));
    let count = |part: &[Token]| part.iter().filter(|t| is_digit(t)).count();
    let find = |part: &[Token], wanted: fn(&Token) -> bool| {
        part.iter().position(wanted).unwrap_or(part.len())
    };
    let (number, exponent) = tokens.split_at(find(tokens, |t| matches!(t, Token::Exponent(_))));
    let (whole, fraction) = number.split_at(find(number, |t| *t == Token::Point));

    // Commas between digits group them, commas after the last digit divide by 1,000.
    let (mut is_grouped, mut thousands) = (false, 0);
    for part in [whole, fraction] {
        for (i, _) in part.iter().enumerate().filter(|(_, t)| **t == Token::Comma) {
            if part[i..].iter().any(is_digit) {
                is_grouped |= part[..i].iter().any(is_digit);
            } else if part[..i].iter().any(is_digit) {
                thousands += 1;
            }
        }
    }
    let percents = tokens.iter().filter(|t| **t == Token::Percent).count() as i32;
    let mut size = n.abs() * 10f64.powi(2 * percents - 3 * thousands);
    if !size.is_finite() {
        return general(n);
    }

    let decimals = count(fraction);
    let round = |n: f64| rounded(n, decimals as f64, f64::round);
    let mut power = 0;
    if !exponent.is_empty() && size > 0. {
        let step = count(whole).max(1) as i32;
        let log = format!("{size:e}");
        let log = log.split_once('e').and_then(|(_, e)| e.parse::<i32>().ok());
        power = log.unwrap_or(0).div_euclid(step) * step;
        let mantissa = |power: i32| size / 10f64.powi(power);
        if round(mantissa(power)) >= 10f64.powi(step) {
            power += step;
        }
        size = mantissa(power);
        if !size.is_finite() {
            return general(n);
        }
    }

    let text = format!("{:.decimals$}", round(size));
    let (before, after) = text.split_once('.').unwrap_or((&text, ""));
    let before = before.trim_start_matches('0');
    let is_zero = before.is_empty() && after.bytes().all(|b| b == b'0');
    let mut out = String::new();
    if n < 0. && !(is_zero && count(tokens) > 0) {
        out.push('-');
    }
    out += &filled(whole, before, is_grouped);
    if count(whole) == 0 && !fraction.is_empty() {
        out += before;
    }
    let mut rest = after;
    for token in fraction {
        match token {
            Token::Point => out.push('.'),
            Token::Digit(kind) => {
                let is_done = rest.bytes().all(|b| b == b'0');
                match kind {
                    '#' if is_done => {}
                    '?' if is_done => out.push(' '),
                    _ => out += rest.get(..1).unwrap_or("0"),
                }
                rest = rest.get(1..).unwrap_or("");
            }
            other => out.extend(literal(other)),
        }
    }
    if let Some((Token::Exponent(is_signed), places)) = exponent.split_first() {
        out.push('E');
        match power {
            ..0 => out.push('-'),
            _ if *is_signed => out.push('+'),
            _ => {}
        }
        let power = match power {
            0 => String::new(),
            power => power.abs().to_string(),
        };
        out += &filled(places, &power, false);
    }
    out
}

fn literal(token: &Token) -> Option<char> {
    match token {
        Token::Literal(c) => Some(*c),
        Token::Percent => Some('%'),
        Token::Slash => Some('/'),
        _ => None,
    }
}

/// Puts digits into their places from the right. Those left over go to the first place.
fn filled(places: &[Token], digits: &str, is_grouped: bool) -> String {
    let first = places.iter().position(|t| matches!(t, Token::Digit(_)));
    let mut rest = digits.chars().rev().peekable();
    let mut out = Vec::new();
    let mut place = 0;
    for (i, token) in places.iter().enumerate().rev() {
        let Token::Digit(kind) = token else {
            out.extend(literal(token));
            continue;
        };
        let filler = match kind {
            '0' => Some('0'),
            '?' => Some(' '),
            _ => None,
        };
        let mut digit = rest.next().or(filler);
        while let Some(c) = digit {
            if is_grouped && place > 0 && place % 3 == 0 {
                out.push(if c == ' ' { ' ' } else { ',' });
            }
            out.push(c);
            place += 1;
            digit = if first == Some(i) { rest.next() } else { None };
        }
    }
    out.iter().rev().collect()
}

/// `None` when the number is not a date.
fn with_date(section: &Section, n: f64, from_1904: bool) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const KOREAN_DAYS: [char; 7] = ['일', '월', '화', '수', '목', '금', '토'];

    let tokens = &section.tokens;
    let is_second = |t: &Token| matches!(t, Token::Date('s', _) | Token::Elapsed('s', _));
    // How many digits of a second follow the token at `i`.
    let decimals = |i: usize| {
        let is_after = i > 0 && tokens[i] == Token::Point && is_second(&tokens[i - 1]);
        let zeros = tokens[i + 1..].iter();
        let zeros = zeros.take_while(|t| **t == Token::Digit('0')).count();
        if is_after { zeros.min(3) } else { 0 }
    };
    let precision = (0..tokens.len()).map(decimals).max().unwrap_or(0) as u32;
    let scale = 10i64.pow(precision);

    let mut day = n.floor();
    let mut ticks = ((n - day) * (DAY * scale) as f64).round() as i64;
    if ticks >= DAY * scale {
        (day, ticks) = (day + 1., 0);
    }
    let (year, month, day_of_month) = date(day, from_1904)?;
    let day = day as i64;
    let weekday = (day + if from_1904 { 5 } else { 6 }).rem_euclid(7) as usize;
    let seconds = ticks / scale;
    let total = day * DAY + seconds;
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let has_halves = section.has(|t| matches!(t, Token::HalfDay(_)));

    // An `m` next to hours or seconds means minutes.
    let is_part = |t: &&Token| matches!(t, Token::Date(..) | Token::Elapsed(..));
    let is_minute = |i: usize| {
        let before = tokens[..i].iter().rev().find(is_part);
        let after = tokens[i + 1..].iter().find(is_part);
        matches!(before, Some(Token::Date('h', _) | Token::Elapsed('h', _)))
            || after.is_some_and(is_second)
    };
    let mut out = String::new();
    let mut skip = 0;
    for (i, token) in tokens.iter().enumerate() {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let padded = |n: i64, width: usize| format!("{n:0width$}", width = width.min(2));
        match *token {
            Token::Date('y', ..=2) => out += &format!("{:02}", year % 100),
            Token::Date('y', _) => out += &format!("{year:04}"),
            Token::Date('m', width) if is_minute(i) => out += &padded(minute, width),
            Token::Date('m', width @ ..=2) => out += &padded(month, width),
            Token::Date('m', width) => {
                let name = MONTHS[(month - 1) as usize];
                match width {
                    _ if section.is_korean => out += &format!("{month}월"),
                    3 => out += &name[..3],
                    5 => out += &name[..1],
                    _ => out += name,
                }
            }
            Token::Date('d', width @ ..=2) => out += &padded(day_of_month, width),
            Token::Date(kind @ ('d' | 'a'), width) => {
                if kind == 'a' || section.is_korean {
                    out.push(KOREAN_DAYS[weekday]);
                    out += if width > 3 { "요일" } else { "" };
                } else {
                    let name = DAYS[weekday];
                    out += if width > 3 { name } else { &name[..3] };
                }
            }
            Token::Date('h', width) => {
                let hour = if has_halves {
                    (hour + 11) % 12 + 1
                } else {
                    hour
                };
                out += &padded(hour, width);
            }
            Token::Date(_, width) => out += &padded(second, width),
            Token::Elapsed(unit, width) => {
                let whole = match unit {
                    'h' => total / 3600,
                    'm' => total / 60,
                    _ => total,
                };
                out += &format!("{whole:0width$}", width = width.min(9));
            }
            Token::HalfDay(is_short) => {
                let name = match (section.is_korean, hour < 12) {
                    (true, true) => "오전",
                    (true, false) => "오후",
                    (false, true) => "AM",
                    (false, false) => "PM",
                };
                let is_cut = is_short && !section.is_korean;
                out += if is_cut { &name[..1] } else { name };
            }
            Token::Point => {
                out.push('.');
                let shown = decimals(i);
                if shown > 0 {
                    let part = ticks % scale / 10i64.pow(precision - shown as u32);
                    out += &format!("{part:0shown$}");
                    skip = shown;
                }
            }
            Token::Comma => out.push(','),
            Token::Digit(kind) => out.push(kind),
            ref other => out.extend(literal(other)),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::grid::CellError;

    fn number(n: f64, format: &str) -> String {
        show(&Value::Number(n), format, false).text
    }

    #[test]
    fn numbers_follow_their_format() {
        for (n, format, expected) in [
            (1234567., "#,##0", "1,234,567"),
            (0., "#,##0", "0"),
            (0., "#,###", ""),
            (-1234.5, "#,##0.00", "-1,234.50"),
            (1.005, "0.00", "1.01"),
            (-0.001, "0.00", "0.00"),
            (0.5, "#.##", ".5"),
            (5.5, ".00", "5.50"),
            (3., "0.0#", "3.0"),
            (0.256, "0.0%", "25.6%"),
            (12_345_678., "#,##0,", "12,346"),
            (1_500_000., "0.0,,\"M\"", "1.5M"),
            (1012345678., "000-0000-0000", "010-1234-5678"),
            (12., "00000", "00012"),
            (-5., "0;(0)", "(5)"),
            (0., "0;-0;\"-\"", "-"),
            (7., "[>=5]\"high\";\"low\"", "high"),
            (3., "[>=5]\"high\";\"low\"", "low"),
            (1500., "[$₩-412]#,##0", "₩1,500"),
            (-1500., "\\$#,##0", "-$1,500"),
            (1234.5, "0.00E+00", "1.23E+03"),
            (0.00012, "0.0E+0", "1.2E-4"),
            (9999., "0.0E+0", "1.0E+4"),
            (12345., "##0.0E+0", "12.3E+3"),
            (5., "@", "5"),
            (2.5, "# ?/?", "2.5"),
            (1e300, "0%", &format!("{}%", general(1e302))),
        ] {
            let shown = number(n, format);
            if n < 1e300 {
                assert_eq!(shown, expected, "{n} {format}");
            } else {
                assert!(shown.len() > 300);
            }
        }
        let red = show(&Value::Number(-3.), "0;[Red]-0", false);
        assert_eq!((red.text.as_str(), red.color), ("-3", Some(0xff0000)));
    }

    #[test]
    fn general_numbers_stay_short() {
        for (n, expected) in [
            (0.1 + 0.2, "0.3"),
            (1. / 3., "0.333333333"),
            (100. / 3., "33.33333333"),
            (12345678901., "12345678901"),
            (123456789012., "1.23457E+11"),
            (-0.00001, "-0.00001"),
            (0.0000123456789, "1.23457E-05"),
            (1e100, "1E+100"),
            (-2., "-2"),
        ] {
            assert_eq!(number(n, ""), expected);
            assert_eq!(number(n, "General"), expected);
        }
    }

    #[test]
    fn dates_and_times_are_shown() {
        // 2025-02-01, a Saturday, at 15:04:05.
        let n = 45689. + (15. * 3600. + 4. * 60. + 5.) / 86400.;
        for (format, expected) in [
            ("yyyy-mm-dd", "2025-02-01"),
            ("yy. m. d.", "25. 2. 1."),
            ("yyyy\"년\" m\"월\" d\"일\" aaaa", "2025년 2월 1일 토요일"),
            ("d-mmm-yy ddd", "1-Feb-25 Sat"),
            ("[$-ko-KR]dddd", "토요일"),
            ("h:mm", "15:04"),
            ("mm:ss.0", "04:05.0"),
            ("h:mm:ss AM/PM", "3:04:05 PM"),
            ("[$-412]AM/PM h:mm", "오후 3:04"),
            ("m/d h:mm", "2/1 15:04"),
        ] {
            assert_eq!(number(n, format), expected, "{format}");
        }
        assert_eq!(number(1.5, "[h]:mm"), "36:00");
        assert_eq!(number(0.999999999, "d h:mm:ss"), "1 0:00:00");
        assert_eq!(number(60., "yyyy-mm-dd"), "1900-02-29");
        assert_eq!(number(-1., "yyyy-mm-dd"), "########");
        let first = show(&Value::Number(0.), "yyyy-mm-dd ddd", true);
        assert_eq!(first.text, "1904-01-01 Fri");
    }

    #[test]
    fn other_values_are_shown() {
        let text = |format| show(&Value::Text("a".into()), format, false).text;
        assert_eq!(text("#,##0"), "a");
        assert_eq!(text("0;-0;0;\"<\"@\">\""), "<a>");
        assert_eq!(number(-4., "0;-0;0;@"), "-4");
        let error = Value::Error(CellError::NotAvailable);
        assert_eq!(show(&error, "0", false).text, "#N/A");
        assert_eq!(show(&Value::Bool(true), "0", false).text, "TRUE");
        // Broken formats must not bring the app down.
        for format in [
            ";", "[", "\"", "\\", "_", "*", "[]", "E+", "[$", ";;;", "0E+", ".", "[h", "s.",
        ] {
            for n in [-1., 0., 1.5, 1e308, 5e-324] {
                number(n, format);
            }
        }
    }
}
