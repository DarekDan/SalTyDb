//! Date formatters made by `NewDateFormatter` and used by `FormatDate` and
//! `ParseDate`: a locale's style patterns and names, a time zone and the
//! unit of the numbers (serial days since 1960, or Unix milliseconds).
//!
//! Locales: `en_US` (the default), `en_GB`, `de_DE`, `fr_FR`; any other
//! locale uses `en_US`. Time zones: `UTC`/`GMT` and fixed offsets
//! (`Etc/GMT+5`, `UTC+05:30`, `GMT-3`); a named zone without a fixed offset
//! (`Europe/Berlin`) is read as UTC.

use saltydb_core::scalar::civil;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Locale {
    EnUs,
    EnGb,
    De,
    Fr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Short,
    Medium,
    Long,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Date,
    Time,
    DateTime,
}

/// One formatter.
#[derive(Debug, Clone)]
pub(crate) struct DateFormatter {
    locale: Locale,
    /// Minutes east of UTC.
    offset: i64,
    /// Whether the zone is UTC itself (named so), not an offset.
    utc: bool,
    unix: bool,
    style: Style,
    kind: Kind,
}

impl Default for DateFormatter {
    fn default() -> Self {
        DateFormatter {
            locale: Locale::EnUs,
            offset: 0,
            utc: true,
            unix: false,
            style: Style::Medium,
            kind: Kind::Date,
        }
    }
}

impl DateFormatter {
    pub(crate) fn new(locale: &str, zone: &str, unit: &str, style: &str, kind: &str) -> DateFormatter {
        let lower = locale.trim().to_ascii_lowercase().replace('-', "_");
        let locale = match lower.as_str() {
            "en_gb" | "en_ie" | "en_au" | "en_nz" => Locale::EnGb,
            l if l.starts_with("de") => Locale::De,
            l if l.starts_with("fr") => Locale::Fr,
            _ => Locale::EnUs,
        };
        let (offset, utc) = zone_offset(zone);
        let unix = unit.trim().eq_ignore_ascii_case("unix");
        let style = match style.trim().to_ascii_lowercase().as_str() {
            "short" => Style::Short,
            "long" => Style::Long,
            "full" => Style::Full,
            _ => Style::Medium,
        };
        let kind = match kind.trim().to_ascii_lowercase().as_str() {
            "time" => Kind::Time,
            "datetime" => Kind::DateTime,
            _ => Kind::Date,
        };
        DateFormatter { locale, offset, utc, unix, style, kind }
    }

    /// The serial date (days since 1960, UTC) a value stands for.
    fn serial(&self, value: f64) -> f64 {
        if self.unix {
            value / 86_400_000.0 + 3653.0
        } else {
            value
        }
    }

    fn value(&self, serial: f64) -> f64 {
        if self.unix {
            (serial - 3653.0) * 86_400_000.0
        } else {
            serial
        }
    }

    /// The formatter's own pattern (its style and type).
    fn style_pattern(&self) -> String {
        let date = date_pattern(self.locale, self.style);
        let time = time_pattern(self.locale, self.style);
        match self.kind {
            Kind::Date => date.to_string(),
            Kind::Time => time.to_string(),
            Kind::DateTime => {
                let joint = match (self.locale, self.style) {
                    (Locale::EnUs | Locale::EnGb, Style::Short | Style::Medium) => ", ",
                    (Locale::EnUs | Locale::EnGb, _) => " 'at' ",
                    (Locale::De, Style::Short | Style::Medium) => ", ",
                    (Locale::De, _) => " 'um' ",
                    (Locale::Fr, Style::Short | Style::Medium) => " ",
                    (Locale::Fr, _) => " 'à' ",
                };
                format!("{date}{joint}{time}")
            }
        }
    }

    pub(crate) fn format(&self, value: f64, pattern: &str) -> String {
        let local = self.serial(value) + self.offset as f64 / 1440.0;
        let pattern = if pattern.is_empty() { self.style_pattern() } else { pattern.to_string() };
        format_pattern(local, &pattern, self)
    }

    pub(crate) fn parse(&self, text: &str, pattern: &str) -> Option<f64> {
        let pattern = if pattern.is_empty() { self.style_pattern() } else { pattern.to_string() };
        let local = super::run::parse_date_in(
            text,
            &pattern,
            &month_names(self.locale, true),
            &month_names(self.locale, false),
        )?;
        Some(self.value(local - self.offset as f64 / 1440.0))
    }

    fn zone_name(&self, long: bool) -> String {
        if self.utc {
            return match (self.locale, long) {
                (_, false) => "UTC".into(),
                (Locale::De, true) => "Koordinierte Weltzeit".into(),
                (Locale::Fr, true) => "temps universel coordonné".into(),
                _ => "Coordinated Universal Time".into(),
            };
        }
        let sign = if self.offset < 0 { '-' } else { '+' };
        let (h, m) = (self.offset.abs() / 60, self.offset.abs() % 60);
        match (long, m) {
            (true, _) => format!("GMT{sign}{h:02}:{m:02}"),
            (false, 0) => format!("GMT{sign}{h}"),
            (false, _) => format!("GMT{sign}{h}:{m:02}"),
        }
    }
}

/// Minutes east of UTC for a zone name, and whether it names UTC itself.
fn zone_offset(zone: &str) -> (i64, bool) {
    let z = zone.trim();
    let upper = z.to_ascii_uppercase();
    if matches!(upper.as_str(), "" | "UTC" | "GMT" | "Z" | "ETC/UTC" | "ETC/GMT" | "UCT" | "ZULU") {
        return (0, true);
    }
    // Etc/GMT+5 is five hours west (the POSIX sign).
    if let Some(rest) = upper.strip_prefix("ETC/GMT") {
        return (offset_text(rest).map_or(0, |m| -m), false);
    }
    for prefix in ["UTC", "GMT"] {
        if let Some(rest) = upper.strip_prefix(prefix) {
            if let Some(m) = offset_text(rest) {
                return (m, false);
            }
        }
    }
    offset_text(&upper).map_or((0, true), |m| (m, false))
}

/// `+5`, `-03:30`, `+0530` as minutes.
fn offset_text(t: &str) -> Option<i64> {
    let (sign, rest) = match t.as_bytes().first()? {
        b'+' => (1, &t[1..]),
        b'-' => (-1, &t[1..]),
        _ => return None,
    };
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?),
        None if rest.len() == 4 => (rest[..2].parse().ok()?, rest[2..].parse().ok()?),
        None => (rest.parse().ok()?, 0),
    };
    Some(sign * (h * 60 + m))
}

fn date_pattern(l: Locale, s: Style) -> &'static str {
    match (l, s) {
        (Locale::EnUs, Style::Short) => "M/d/yy",
        (Locale::EnUs, Style::Medium) => "MMM d, y",
        (Locale::EnUs, Style::Long) => "MMMM d, y",
        (Locale::EnUs, Style::Full) => "EEEE, MMMM d, y",
        (Locale::EnGb, Style::Short) => "dd/MM/y",
        (Locale::EnGb, Style::Medium) => "d MMM y",
        (Locale::EnGb, Style::Long) => "d MMMM y",
        (Locale::EnGb, Style::Full) => "EEEE d MMMM y",
        (Locale::De, Style::Short) => "dd.MM.yy",
        (Locale::De, Style::Medium) => "dd.MM.y",
        (Locale::De, Style::Long) => "d. MMMM y",
        (Locale::De, Style::Full) => "EEEE, d. MMMM y",
        (Locale::Fr, Style::Short) => "dd/MM/y",
        (Locale::Fr, Style::Medium) => "d MMM y",
        (Locale::Fr, Style::Long) => "d MMMM y",
        (Locale::Fr, Style::Full) => "EEEE d MMMM y",
    }
}

fn time_pattern(l: Locale, s: Style) -> &'static str {
    match (l, s) {
        (Locale::EnUs, Style::Short) => "h:mm a",
        (Locale::EnUs, Style::Medium) => "h:mm:ss a",
        (Locale::EnUs, Style::Long) => "h:mm:ss a z",
        (Locale::EnUs, Style::Full) => "h:mm:ss a zzzz",
        (_, Style::Short) => "HH:mm",
        (_, Style::Medium) => "HH:mm:ss",
        (_, Style::Long) => "HH:mm:ss z",
        (_, Style::Full) => "HH:mm:ss zzzz",
    }
}

fn month_names(l: Locale, long: bool) -> [&'static str; 12] {
    match (l, long) {
        (Locale::EnUs | Locale::EnGb, true) => [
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
        ],
        (Locale::EnUs | Locale::EnGb, false) => {
            ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        }
        (Locale::De, true) => [
            "Januar",
            "Februar",
            "März",
            "April",
            "Mai",
            "Juni",
            "Juli",
            "August",
            "September",
            "Oktober",
            "November",
            "Dezember",
        ],
        (Locale::De, false) => {
            ["Jan.", "Feb.", "März", "Apr.", "Mai", "Juni", "Juli", "Aug.", "Sept.", "Okt.", "Nov.", "Dez."]
        }
        (Locale::Fr, true) => [
            "janvier",
            "février",
            "mars",
            "avril",
            "mai",
            "juin",
            "juillet",
            "août",
            "septembre",
            "octobre",
            "novembre",
            "décembre",
        ],
        (Locale::Fr, false) => {
            ["janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.", "déc."]
        }
    }
}

fn day_names(l: Locale, long: bool) -> [&'static str; 7] {
    match (l, long) {
        (Locale::EnUs | Locale::EnGb, true) => {
            ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"]
        }
        (Locale::EnUs | Locale::EnGb, false) => ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
        (Locale::De, true) => ["Sonntag", "Montag", "Dienstag", "Mittwoch", "Donnerstag", "Freitag", "Samstag"],
        (Locale::De, false) => ["So.", "Mo.", "Di.", "Mi.", "Do.", "Fr.", "Sa."],
        (Locale::Fr, true) => ["dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi"],
        (Locale::Fr, false) => ["dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam."],
    }
}

/// The serial day of 1 January of a serial day's year.
fn year_start(day: i64) -> i64 {
    let (y, m, d) = civil(day);
    day - (saltydb_core::time::days_from_civil(y, m, d) - saltydb_core::time::days_from_civil(y, 1, 1))
}

/// The week of the year of a serial day. In English (the US) weeks start
/// on Sunday, the first holds 1 January, and the week that holds the next
/// 1 January is that year's first already (31 December 2019 is in week 1,
/// as the reference server writes it). Elsewhere weeks start on Monday and belong to the
/// year their Thursday is in (ISO 8601).
fn week_of_year(day: i64, locale: Locale) -> i64 {
    // 1960-01-01, serial day 0, was a Friday.
    let from_sunday = (day + 5).rem_euclid(7);
    let from_monday = (day + 4).rem_euclid(7);
    match locale {
        Locale::EnUs => {
            let sunday = day - from_sunday;
            if year_start(sunday + 6) > year_start(sunday) && year_start(sunday + 6) <= sunday + 6 {
                return 1;
            }
            let start = year_start(day);
            (day - start + (start + 5).rem_euclid(7)) / 7 + 1
        }
        _ => {
            let thursday = day - from_monday + 3;
            (thursday - year_start(thursday)) / 7 + 1
        }
    }
}

/// A serial date in a pattern, for `FormatDate`: in English, as the
/// reference server writes it without a formatter.
pub(crate) fn format_date(serial: f64, pattern: &str) -> String {
    format_pattern(serial, pattern, &DateFormatter::default())
}

/// A local serial date in a pattern (`yyyy-MM-dd`, `EEEE`, `'text'`, `z`),
/// with the letters of the reference server's patterns (checked against
/// its `FormatDate`).
fn format_pattern(serial: f64, pattern: &str, f: &DateFormatter) -> String {
    // (Bounded as `civil_from_days` bounds a day: past it, the weekday and
    // the year's start of a serial of 1e300 overflowed.)
    let serial = if serial.is_nan() { 0.0 } else { serial.clamp(-1e12, 1e12) };
    let day = serial.floor() as i64;
    let (y, m, d) = civil(day);
    let secs = ((serial - serial.floor()) * 86_400.0).round() as i64;
    let (hh, mi, ss) = (secs / 3600 % 24, secs / 60 % 60, secs % 60);
    // 1960-01-01 was a Friday.
    let weekday = (5 + day).rem_euclid(7) as usize;
    let day_of_year = day - year_start(day) + 1;
    let week_of_year = week_of_year(day, f.locale);
    let quarter = i64::from((m - 1) / 3 + 1);
    let p: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < p.len() {
        let c = p[i];
        if c == '\'' {
            // Quoted text; '' is a quote.
            if p.get(i + 1) == Some(&'\'') {
                out.push('\'');
                i += 2;
                continue;
            }
            i += 1;
            while i < p.len() && p[i] != '\'' {
                out.push(p[i]);
                i += 1;
            }
            i += 1;
            continue;
        }
        let mut run = 1;
        while i + run < p.len() && p[i + run] == c {
            run += 1;
        }
        let pad = |v: i64| format!("{v:0run$}");
        match c {
            'y' if run == 2 => out.push_str(&format!("{:02}", y.rem_euclid(100))),
            'y' => out.push_str(&pad(y)),
            'M' if run >= 4 => out.push_str(month_names(f.locale, true)[(m - 1) as usize]),
            'M' if run == 3 => out.push_str(month_names(f.locale, false)[(m - 1) as usize]),
            'M' => out.push_str(&pad(i64::from(m))),
            'd' => out.push_str(&pad(i64::from(d))),
            'E' if run >= 4 => out.push_str(day_names(f.locale, true)[weekday]),
            'E' => out.push_str(day_names(f.locale, false)[weekday]),
            'H' => out.push_str(&pad(hh)),
            'h' => out.push_str(&pad(if hh % 12 == 0 { 12 } else { hh % 12 })),
            'm' => out.push_str(&pad(mi)),
            's' => out.push_str(&pad(ss)),
            'a' => out.push_str(if hh < 12 { "AM" } else { "PM" }),
            'z' => out.push_str(&f.zone_name(run >= 4)),
            'Q' | 'q' if run == 3 => out.push_str(&format!("Q{quarter}")),
            'Q' | 'q' if run >= 4 => {
                out.push_str(["1st quarter", "2nd quarter", "3rd quarter", "4th quarter"][(quarter - 1) as usize])
            }
            'Q' | 'q' => out.push_str(&pad(quarter)),
            'D' => out.push_str(&pad(day_of_year)),
            'w' => out.push_str(&pad(week_of_year)),
            // (The extended year: the year, for the years a model has.)
            'u' => out.push_str(&pad(y)),
            'k' => out.push_str(&pad(if hh == 0 { 24 } else { hh })),
            'K' => out.push_str(&pad(hh % 12)),
            // Fractions of a second: a serial date holds whole seconds here.
            'S' => out.push_str(&pad(0)),
            'G' => out.push_str(if y > 0 { "AD" } else { "BC" }),
            other => (0..run).for_each(|_| out.push(other)),
        }
        i += run;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_as_the_reference_server_gives_them() {
        let serial = 21550.75; // 2019-01-01 18:00 UTC
        let f = DateFormatter::new("", "", "", "", "");
        assert_eq!(f.format(serial, ""), "Jan 1, 2019");
        assert_eq!(f.format(serial, "yyyy-MM-dd HH:mm"), "2019-01-01 18:00");
        let short = DateFormatter::new("en_US", "UTC", "serial", "short", "datetime");
        assert_eq!(short.format(0.0, ""), "1/1/60, 12:00 AM");
        assert_eq!(
            DateFormatter::new("en_GB", "Etc/GMT+5", "serial", "long", "date").format(serial, ""),
            "1 January 2019"
        );
        assert_eq!(
            DateFormatter::new("en_US", "UTC", "serial", "full", "time").format(serial, ""),
            "6:00:00 PM Coordinated Universal Time"
        );
        let unix = DateFormatter::new("en_US", "UTC", "unix", "short", "datetime");
        assert_eq!(unix.format(86_400.5, ""), "1/1/70, 12:01 AM");
        let de = DateFormatter::new("de_DE", "UTC+01:00", "serial", "full", "datetime");
        assert_eq!(de.format(serial, "EEEE d. MMMM yyyy HH:mm"), "Dienstag 1. Januar 2019 19:00");
        assert_eq!(f.parse("2019-01-01", "yyyy-MM-dd"), Some(21550.0));
    }

    /// What the reference server's `FormatDate` gives for each pattern letter, at
    /// 2019-01-01 18:00 (and 200 days later for the quarters).
    #[test]
    fn pattern_letters_as_the_reference_server_writes_them() {
        let at = 21550.75;
        for (pattern, expected) in [
            ("y|yy|yyy|yyyy", "2019|19|2019|2019"),
            ("M|MM|MMM|MMMM", "1|01|Jan|January"),
            ("E|EEE|EEEE", "Tue|Tue|Tuesday"),
            ("'at' h a|hh|H|HH|''", "at 6 PM|06|18|18|'"),
            ("q|qq|qqq|qqqq", "1|01|Q1|1st quarter"),
            ("D|DDD|w|u|k|K|S|SSS|G", "1|001|1|2019|18|6|0|000|AD"),
        ] {
            assert_eq!(format_date(at, pattern), expected, "{pattern}");
        }
        assert_eq!(format_date(at + 200.0, "Q|QQ|QQQ|QQQQ"), "3|03|Q3|3rd quarter");
        // Weeks around the ends of years, as the reference server writes them (US weeks).
        for (days, expected) in
            [(364.0, "1 365 2019"), (733.0, "2 3 2021"), (368.0, "1 4 2020"), (731.0, "1 1 2021"), (-1.0, "1 365 2018")]
        {
            assert_eq!(format_date(at + days, "w D yyyy"), expected, "{days}");
        }
        // ISO weeks elsewhere: 2021-01-03 is a Sunday of week 53 of 2020,
        // 2019-12-31 a Tuesday of week 1 of 2020, 2019-01-01 in week 1.
        let de = DateFormatter::new("de_DE", "UTC", "serial", "short", "date");
        assert_eq!(format_pattern(at + 733.0, "w", &de), "53");
        assert_eq!(format_pattern(at + 364.0, "w", &de), "1");
        assert_eq!(format_pattern(at, "w", &de), "1");
    }

    /// A serial past every year a date holds is written at the bound, not
    /// overflowed: as `TIMST` and `DATE` bound it.
    #[test]
    fn a_date_past_every_year_is_written_at_the_bound() {
        let far = format_date(1e300, "yyyy-MM-dd E D w");
        assert_eq!(far, format_date(1e12, "yyyy-MM-dd E D w"));
        assert_eq!(far, "2737908966-12-27 Sat 362 52");
        let before = format_date(-1e300, "yyyy-MM-dd E D w");
        assert_eq!(before, format_date(-1e12, "yyyy-MM-dd E D w"));
        assert_eq!(format_date(f64::NAN, "yyyy-MM-dd"), "1960-01-01");
        assert_eq!(format_date(9.223_372_036_854_776e18, "yyyy"), format_date(1e12, "yyyy"));
    }
}
