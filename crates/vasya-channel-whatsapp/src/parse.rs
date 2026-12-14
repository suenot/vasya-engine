//! Parser for WhatsApp "Export chat" text files.
//!
//! Handles the iOS form `[12.03.2024, 14:05:33] Name: text` and the Android
//! form `12/03/2024, 14:05 - Name: text`, 24-hour and AM/PM clocks, two- and
//! four-digit years, ISO dates, multi-line messages and system lines (no
//! sender). Exports carry no time zone, so the caller gives an offset.
//!
//! Day/month order is ambiguous in exports such as `3/4/24`. With
//! [`DateOrder::Auto`] the whole file decides: a first field above 12 means
//! day first, a second field above 12 means month first, otherwise day first.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DateOrder {
    #[default]
    Auto,
    DayFirst,
    MonthFirst,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMessage {
    /// Unix seconds.
    pub ts: i64,
    /// `None` for system lines such as "Messages are end-to-end encrypted".
    pub sender: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedChat {
    pub messages: Vec<ParsedMessage>,
    /// Lines before the first header that belong to no message.
    pub skipped_lines: usize,
}

struct RawDate {
    first: u32,
    second: u32,
    third: u32,
    iso: bool,
    h: u32,
    mi: u32,
    s: u32,
}

fn clean(line: &str) -> String {
    line.chars()
        .filter(|c| !matches!(c, '\u{200e}' | '\u{200f}' | '\u{feff}' | '\u{202a}'..='\u{202e}'))
        .map(|c| if matches!(c, '\u{202f}' | '\u{a0}') { ' ' } else { c })
        .collect()
}

fn split_header(line: &str) -> Option<(&str, &str)> {
    if let Some(r) = line.strip_prefix('[') {
        let end = r.find(']')?;
        if end > 40 {
            return None;
        }
        let rest = &r[end + 1..];
        return Some((&r[..end], rest.strip_prefix(' ').unwrap_or(rest)));
    }
    let idx = line.find(" - ")?;
    if idx > 40 {
        return None;
    }
    Some((&line[..idx], &line[idx + 3..]))
}

fn parse_stamp(s: &str) -> Option<RawDate> {
    let s = s.trim();
    let i = s.find([',', ' '])?;
    let date = &s[..i];
    let time = s[i + 1..].trim_start_matches([',', ' ']);
    let parts: Vec<&str> = date
        .split(['/', '.', '-'])
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() != 3 || parts.iter().any(|p| p.len() > 4 || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let n: Vec<u32> = parts.iter().map(|p| p.parse().unwrap_or(0)).collect();
    let iso = parts[0].len() == 4;
    let compact = time.to_lowercase().replace(['.', ' '], "");
    let (clock, meridiem) = if let Some(c) = compact.strip_suffix("am") {
        (c.to_string(), Some(false))
    } else if let Some(c) = compact.strip_suffix("pm") {
        (c.to_string(), Some(true))
    } else {
        (compact, None)
    };
    let t: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&t.len()) || t.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let mut h: u32 = t[0].parse().ok()?;
    let mi: u32 = t[1].parse().ok()?;
    let s: u32 = t.get(2).map_or(Some(0), |v| v.parse().ok())?;
    if let Some(pm) = meridiem {
        if h == 0 || h > 12 {
            return None;
        }
        h = h % 12 + if pm { 12 } else { 0 };
    }
    if h > 23 || mi > 59 || s > 60 {
        return None;
    }
    Some(RawDate {
        first: n[0],
        second: n[1],
        third: n[2],
        iso,
        h,
        mi,
        s,
    })
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn timestamp(r: &RawDate, day_first: bool, offset_minutes: i32) -> Option<i64> {
    let (y, m, d) = if r.iso {
        (r.first, r.second, r.third)
    } else {
        let y = if r.third < 100 { r.third + 2000 } else { r.third };
        if day_first {
            (y, r.second, r.first)
        } else {
            (y, r.first, r.second)
        }
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y as i64, m as i64, d as i64);
    Some(days * 86400 + (r.h * 3600 + r.mi * 60 + r.s) as i64 - offset_minutes as i64 * 60)
}

fn split_sender(rest: &str) -> (Option<String>, String) {
    if let Some(i) = rest.find(": ") {
        let name = rest[..i].trim();
        if !name.is_empty() && i <= 100 {
            return (Some(name.to_string()), rest[i + 2..].to_string());
        }
    }
    (None, rest.to_string())
}

/// Parse an exported chat. `offset_minutes` is the export's UTC offset
/// (minutes east of UTC); the stored timestamps are UTC.
pub fn parse_export(text: &str, order: DateOrder, offset_minutes: i32) -> ParsedChat {
    struct Entry {
        stamp: RawDate,
        rest: String,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut skipped = 0usize;
    for line in text.lines() {
        let line = clean(line);
        match split_header(&line).and_then(|(h, r)| parse_stamp(h).map(|s| (s, r.to_string()))) {
            Some((stamp, rest)) => entries.push(Entry { stamp, rest }),
            None => match entries.last_mut() {
                Some(last) => {
                    last.rest.push('\n');
                    last.rest.push_str(&line);
                }
                None => {
                    if !line.trim().is_empty() {
                        skipped += 1;
                    }
                }
            },
        }
    }
    let plain = entries.iter().filter(|e| !e.stamp.iso);
    let day_first = match order {
        DateOrder::DayFirst => true,
        DateOrder::MonthFirst => false,
        DateOrder::Auto => {
            let (mut first_big, mut second_big) = (false, false);
            for e in plain {
                first_big |= e.stamp.first > 12;
                second_big |= e.stamp.second > 12;
            }
            !(second_big && !first_big)
        }
    };
    let mut messages = Vec::with_capacity(entries.len());
    for e in entries {
        let Some(ts) = timestamp(&e.stamp, day_first, offset_minutes) else {
            skipped += 1;
            continue;
        };
        let (sender, text) = split_sender(&e.rest);
        messages.push(ParsedMessage {
            ts,
            sender,
            text: text.trim_end().to_string(),
        });
    }
    ParsedChat {
        messages,
        skipped_lines: skipped,
    }
}

/// Chat title from an export file name such as "WhatsApp Chat with Ivan.txt"
/// or "Чат WhatsApp с Иван.txt".
pub fn title_from_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = base.strip_suffix(".txt").or_else(|| base.strip_suffix(".TXT")).unwrap_or(base);
    for marker in ["WhatsApp Chat with ", "WhatsApp Chat - ", "WhatsApp Chat ", "Чат WhatsApp с ", "Чат WhatsApp - ", "Chat de WhatsApp con "] {
        if let Some(rest) = stem.strip_prefix(marker) {
            return rest.trim().to_string();
        }
    }
    stem.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_24h_day_first_with_multiline_and_system() {
        let t = "12/03/2024, 14:05 - Messages and calls are end-to-end encrypted.\n\
                 12/03/2024, 14:06 - Ivan: hello\nsecond line\n\
                 13/03/2024, 09:00 - Me: ok";
        let c = parse_export(t, DateOrder::Auto, 0);
        assert_eq!(c.messages.len(), 3);
        assert_eq!(c.messages[0].sender, None);
        assert_eq!(c.messages[1].sender.as_deref(), Some("Ivan"));
        assert_eq!(c.messages[1].text, "hello\nsecond line");
        // 2024-03-12 14:06:00 UTC
        assert_eq!(c.messages[1].ts, 1710252360);
        assert_eq!(c.messages[2].ts - c.messages[1].ts, 18 * 3600 + 54 * 60);
    }

    #[test]
    fn ios_brackets_with_invisible_marks_and_seconds() {
        let t = "\u{200e}[12.03.24, 14:05:33] Ivan: \u{200e}<attached: 0001-PHOTO.jpg>\n[12.03.24, 14:06:00] Me: yes";
        let c = parse_export(t, DateOrder::Auto, 0);
        assert_eq!(c.messages.len(), 2);
        assert_eq!(c.messages[0].text, "<attached: 0001-PHOTO.jpg>");
        assert_eq!(c.messages[0].ts, 1710252333);
    }

    #[test]
    fn us_month_first_detected_and_12h_clock() {
        let t = "3/25/24, 2:05 PM - A: x\n3/26/24, 12:00 AM - B: y";
        let c = parse_export(t, DateOrder::Auto, 0);
        assert_eq!(c.messages.len(), 2);
        // 2024-03-25 14:05 UTC, then 2024-03-26 00:00 UTC
        assert_eq!(c.messages[0].ts, 1711375500);
        assert_eq!(c.messages[1].ts, 1711411200);
    }

    #[test]
    fn ambiguous_defaults_to_day_first_and_hint_overrides() {
        let t = "03/04/2024, 10:00 - A: x";
        let d = parse_export(t, DateOrder::Auto, 0).messages[0].ts;
        let m = parse_export(t, DateOrder::MonthFirst, 0).messages[0].ts;
        assert_eq!(d, 1712138400); // 3 April
        assert_eq!(m, 1709546400); // 4 March
    }

    #[test]
    fn utc_offset_is_applied() {
        let t = "12/03/2024, 14:05 - A: x";
        let utc = parse_export(t, DateOrder::Auto, 0).messages[0].ts;
        let msk = parse_export(t, DateOrder::Auto, 180).messages[0].ts;
        assert_eq!(utc - msk, 3 * 3600);
    }

    #[test]
    fn iso_dates_and_leading_junk() {
        let t = "preamble line\n2024-03-12, 14:05 - A: x";
        let c = parse_export(t, DateOrder::Auto, 0);
        assert_eq!(c.skipped_lines, 1);
        assert_eq!(c.messages[0].ts, 1710252300);
    }

    #[test]
    fn titles_from_file_names() {
        assert_eq!(title_from_filename("WhatsApp Chat with Ivan Petrov.txt"), "Ivan Petrov");
        assert_eq!(title_from_filename("/x/Чат WhatsApp с Иван.txt"), "Иван");
        assert_eq!(title_from_filename("notes.txt"), "notes");
    }
}
