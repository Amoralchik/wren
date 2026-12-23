//! When a watch runs: `every 30m`, `every 2h`, `daily 08:00`, or five cron
//! fields. All in the server's local time, counted in whole minutes.

const MINUTES_PER_DAY: i64 = 24 * 60;
/// Long enough to meet every leap day.
const LOOK_AHEAD_DAYS: i64 = 366 * 8;

pub const EXAMPLES: &str =
    "Start with when: 'every 30m', 'every 2h', 'daily 08:00', or cron such as '0 9 * * 1'";

/// The five cron fields, each as one bit per allowed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// Cron's odd rule: when both day fields are given, either may match.
    either_day: bool,
}

impl Schedule {
    /// Splits `every 30m is the site up?` into the schedule, the words that
    /// describe it, and the rest.
    pub fn split(text: &str) -> Result<(Self, String, String), String> {
        let words: Vec<&str> = text.split_whitespace().collect();
        let first = words.first().map(|word| word.to_lowercase());
        let used = match first.as_deref() {
            // "every 30 minutes" is as good as "every 30m".
            Some("every") if words.get(1).is_some_and(|w| w.parse::<u32>().is_ok()) => 3,
            Some("every" | "daily") => 2,
            _ => 5,
        };
        if words.len() < used {
            return Err(EXAMPLES.to_owned());
        }
        let when = words[..used].join(" ");
        let schedule = Self::parse(&when)?;
        // Cuts the original text, so line breaks in the task stay.
        let mut rest = text.trim_start();
        for word in &words[..used] {
            rest = rest[word.len()..].trim_start();
        }
        Ok((schedule, when, rest.trim_end().to_owned()))
    }

    pub fn parse(when: &str) -> Result<Self, String> {
        let lower = when.to_lowercase();
        let words: Vec<&str> = lower.split_whitespace().collect();
        match words.as_slice() {
            ["every", rest @ ..] => Self::cron(&every(&rest.concat())?),
            ["daily", time] => {
                let (hour, minute) = time.split_once(':').ok_or(EXAMPLES)?;
                Self::cron(&format!("{minute} {hour} * * *"))
            }
            _ => Self::cron(&lower),
        }
    }

    fn cron(text: &str) -> Result<Self, String> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields[..] else {
            return Err(EXAMPLES.to_owned());
        };
        let mut schedule = Self {
            minutes: field(minutes, 0, 59)?,
            hours: field(hours, 0, 23)?,
            days: field(days, 1, 31)?,
            months: field(months, 1, 12)?,
            weekdays: field(weekdays, 0, 7)?,
            either_day: !days.starts_with('*') && !weekdays.starts_with('*'),
        };
        // Sunday is both 0 and 7.
        schedule.weekdays |= schedule.weekdays >> 7 & 1;
        if schedule.next(0).is_none() {
            return Err(format!("'{text}' never comes up"));
        }
        Ok(schedule)
    }

    /// Whether a run falls after minute `since`, up to and including `now`.
    /// Several missed runs count as one.
    pub fn due(&self, since: i64, now: i64) -> bool {
        self.next(since).is_some_and(|next| next <= now)
    }

    /// The first run after this minute.
    pub fn next(&self, after: i64) -> Option<i64> {
        let start = after + 1;
        let first_day = start.div_euclid(MINUTES_PER_DAY);
        (first_day..first_day + LOOK_AHEAD_DAYS)
            .filter(|day| self.runs_on(*day))
            .flat_map(|day| (0..MINUTES_PER_DAY).map(move |minute| (day, minute)))
            .filter(|(_, minute)| has(self.hours, minute / 60) && has(self.minutes, minute % 60))
            .map(|(day, minute)| day * MINUTES_PER_DAY + minute)
            .find(|minute| *minute >= start)
    }

    /// How often it runs on a day it runs at all.
    pub fn runs_per_day(&self) -> u32 {
        self.hours.count_ones() * self.minutes.count_ones()
    }

    fn runs_on(&self, day: i64) -> bool {
        let (month, day_of_month) = month_and_day(day);
        // Day 0, 1 January 1970, was a Thursday.
        let weekday = has(self.weekdays, (day + 4).rem_euclid(7));
        let day_of_month = has(self.days, day_of_month);
        has(self.months, month)
            && if self.either_day {
                weekday || day_of_month
            } else {
                weekday && day_of_month
            }
    }
}

/// Turns `30m` or `2hours` into cron. Only steps that fit evenly in an hour
/// or a day, because cron would run any other at uneven distances.
fn every(step: &str) -> Result<String, String> {
    let digits = step.chars().take_while(char::is_ascii_digit).count();
    let (number, unit) = step.split_at(digits);
    let number: u32 = number.parse().map_err(|_| EXAMPLES.to_owned())?;
    let (whole, cron) = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => (60, format!("*/{number} * * * *")),
        "h" | "hour" | "hours" => (24, format!("0 */{number} * * *")),
        _ => return Err(EXAMPLES.to_owned()),
    };
    if number == 0 || number >= whole || whole % number != 0 {
        return Err(format!(
            "'every {step}' does not fit evenly. Use 1, 2, 3, 4, 5, 6, 10, 12, 15, 20 or 30 \
             minutes, or 1, 2, 3, 4, 6, 8 or 12 hours"
        ));
    }
    Ok(cron)
}

/// One cron field: `*`, `5`, `1-5`, `*/10`, `1-30/5`, and lists of those.
fn field(text: &str, min: u32, max: u32) -> Result<u64, String> {
    let wrong = || format!("'{text}' is not a valid time field (allowed: {min}-{max}). {EXAMPLES}");
    let number = |text: &str| {
        text.parse::<u32>()
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(wrong)
    };
    let mut allowed = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, Some(step)),
            None => (part, None),
        };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => (number(from)?, number(to)?),
            // "5/10" means from 5 to the end, in steps of 10.
            None if step.is_some() => (number(range)?, max),
            None => (number(range)?, number(range)?),
        };
        let step = match step {
            Some(step) => step
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(wrong)?,
            None => 1,
        };
        if from > to {
            return Err(wrong());
        }
        for value in (from..=to).step_by(step) {
            allowed |= 1 << value;
        }
    }
    Ok(allowed)
}

fn has(bits: u64, value: i64) -> bool {
    bits >> value & 1 == 1
}

/// The month and the day of the month, from days since 1 January 1970.
/// Counts in years that start in March, so a leap day comes last.
fn month_and_day(days: i64) -> (i64, i64) {
    let days = days + 719_468;
    let day_of_era = days.rem_euclid(146_097);
    let year = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year + year / 4 - year / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    (month, day)
}

#[cfg(test)]
mod tests {
    use super::{MINUTES_PER_DAY, Schedule, month_and_day};

    /// Wednesday 23 December 2026, 00:00.
    const WEDNESDAY: i64 = 20_810 * MINUTES_PER_DAY;

    fn at(hour: i64, minute: i64) -> i64 {
        WEDNESDAY + hour * 60 + minute
    }

    fn next(when: &str, after: i64) -> i64 {
        Schedule::parse(when)
            .expect("a schedule")
            .next(after)
            .expect("a next run")
    }

    #[test]
    fn dates() {
        assert_eq!(month_and_day(0), (1, 1));
        assert_eq!(month_and_day(20_810), (12, 23));
        // 29 February 2024 and the day after.
        assert_eq!(month_and_day(19_782), (2, 29));
        assert_eq!(month_and_day(19_783), (3, 1));
    }

    #[test]
    fn next_runs() {
        assert_eq!(next("every 30m", at(8, 0)), at(8, 30));
        assert_eq!(next("every 30 minutes", at(8, 29)), at(8, 30));
        assert_eq!(next("Every 2h", at(23, 0)), at(24, 0));
        assert_eq!(next("daily 08:05", at(8, 4)), at(8, 5));
        assert_eq!(next("daily 08:05", at(8, 5)), at(32, 5));
        // Monday the 28th, and Sunday the 27th by both its numbers.
        assert_eq!(next("0 9 * * 1", at(0, 0)), at(5 * 24 + 9, 0));
        assert_eq!(next("0 9 * * 0", at(0, 0)), at(4 * 24 + 9, 0));
        assert_eq!(next("0 9 * * 7", at(0, 0)), at(4 * 24 + 9, 0));
        // Either day field may match when both are given.
        assert_eq!(next("0 9 24 * 1", at(0, 0)), at(24 + 9, 0));
        assert_eq!(next("0 9 1 1 *", at(0, 0)), at(9 * 24 + 9, 0));
        assert_eq!(next("10-20/5,50 * * * *", at(8, 15)), at(8, 20));
        assert_eq!(next("10-20/5,50 * * * *", at(8, 20)), at(8, 50));
    }

    #[test]
    fn missed_runs_count_once_and_a_run_is_never_repeated() {
        let hourly = Schedule::parse("every 1h").expect("a schedule");
        assert!(!hourly.due(at(8, 0), at(8, 59)));
        assert!(hourly.due(at(8, 0), at(9, 0)));
        assert!(hourly.due(at(8, 0), at(20, 0)));
        assert!(!hourly.due(at(9, 0), at(9, 0)));
        // The clock goes back an hour: nothing runs a second time.
        assert!(!hourly.due(at(9, 0), at(8, 0)));
    }

    #[test]
    fn splits_the_schedule_from_the_task() {
        for (text, when, rest) in [
            ("every 30m is it up?", "every 30m", "is it up?"),
            ("every 2 hours  a\nb ", "every 2 hours", "a\nb"),
            ("daily 08:00 backups", "daily 08:00", "backups"),
            ("0 9 * * 1 updates", "0 9 * * 1", "updates"),
            ("every 5m", "every 5m", ""),
        ] {
            let (_, found_when, found_rest) = Schedule::split(text).expect("splits");
            assert_eq!((found_when.as_str(), found_rest.as_str()), (when, rest));
        }
    }

    #[test]
    fn mistakes_are_refused() {
        for text in [
            "",
            "is the site up?",
            "every day at noon",
            "every 7m x",
            "every 0m x",
            "every 60m x",
            "daily 8 x",
            "daily 25:00 x",
            "60 * * * * x",
            "5-1 * * * * x",
            "*/0 * * * * x",
            "0 0 31 2 * x",
        ] {
            assert!(Schedule::split(text).is_err(), "'{text}'");
        }
    }

    #[test]
    fn counts_the_runs() {
        let runs = |when| Schedule::parse(when).expect("a schedule").runs_per_day();
        assert_eq!(runs("every 30m"), 48);
        assert_eq!(runs("daily 08:00"), 1);
    }
}
