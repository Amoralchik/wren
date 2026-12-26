//! What the model calls cost, and the owner's limits per day and per month.
//!
//! Every call is counted the moment it is answered, so failed jobs, old watch
//! checks and looking back count too. Days and months are in the server's
//! local time, like schedules.
//!
//! A limit can be passed by the calls that are running when it is reached,
//! and by the last call that sums up a job.

use rusqlite::{OptionalExtension, params};

use crate::jobs::queue::{Job, Queue, db};
use crate::settings;

pub const DAILY: &str = "WREN_DAILY_LIMIT_USD";
pub const MONTHLY: &str = "WREN_MONTHLY_LIMIT_USD";
const DEFAULT_DAILY: f64 = 5.0;
const DEFAULT_MONTHLY: f64 = 30.0;

/// The kind of the calls that look back on a finished job.
const LOOKING_BACK: &str = "look back";
const MOST_EXPENSIVE: u32 = 5;
/// The part of a limit after which the owner is warned.
const WARN_AT: f64 = 0.8;
const REQUEST_CHARS: usize = 50;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub day: f64,
    pub month: f64,
}

impl Limits {
    /// Read again before every call, so a raised limit counts at once.
    pub fn from_settings() -> Result<Self, String> {
        let limit = |name, default| {
            let limit: f64 = settings::number(name, default)?;
            // "nan" is a number to Rust, and nothing is ever above it.
            if limit.is_finite() && limit > 0.0 {
                Ok(limit)
            } else {
                Err(format!("{name} must be a number above 0"))
            }
        };
        Ok(Self {
            day: limit(DAILY, DEFAULT_DAILY)?,
            month: limit(MONTHLY, DEFAULT_MONTHLY)?,
        })
    }
}

/// A limit that is used up.
#[derive(Debug, PartialEq)]
pub struct Reached {
    /// For a job that cannot go on.
    pub reason: String,
    /// For the owner, once per limit and period.
    news: String,
    /// The period and the limit, so a raised limit that is reached again is
    /// news again.
    key: String,
}

/// Counts one model call. `cost` is `None` when the provider does not say.
pub fn record(
    queue: &Queue,
    job: &Job,
    looking_back: bool,
    cost: Option<f64>,
) -> Result<(), String> {
    let cost = cost.filter(|cost| cost.is_finite() && *cost >= 0.0);
    let kind = if looking_back {
        LOOKING_BACK
    } else {
        job.kind.as_str()
    };
    queue
        .conn
        .execute(
            "INSERT INTO spending (day, kind, source, cost_usd, calls, unpriced)
             VALUES (date('now', 'localtime'), ?1, ?2, ?3, 1, ?4)
             ON CONFLICT (day, kind, source) DO UPDATE SET
                 cost_usd = cost_usd + excluded.cost_usd,
                 calls = calls + 1,
                 unpriced = unpriced + excluded.unpriced",
            params![
                kind,
                job.watch_id.unwrap_or(job.id),
                cost.unwrap_or(0.0),
                cost.is_none()
            ],
        )
        .map_err(db)?;
    Ok(())
}

/// Spent today and this month.
fn totals(queue: &Queue) -> Result<(f64, f64), String> {
    queue
        .conn
        .query_row(
            "SELECT coalesce(sum(cost_usd) FILTER (WHERE day = date('now', 'localtime')), 0.0),
                    coalesce(sum(cost_usd), 0.0)
             FROM spending WHERE day >= date('now', 'localtime', 'start of month')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(db)
}

/// What was spent in the running day or month, against its limit.
struct Period {
    whose: &'static str,
    spent: f64,
    limit: f64,
    setting: &'static str,
    until: &'static str,
    format: &'static str,
}

impl Period {
    /// The date or month and the limit, such as `2026-12-23 5`.
    fn key(&self, queue: &Queue) -> Result<String, String> {
        let date: String = queue
            .conn
            .query_row(
                "SELECT strftime(?1, 'now', 'localtime')",
                params![self.format],
                |row| row.get(0),
            )
            .map_err(db)?;
        Ok(format!("{date} {}", self.limit))
    }
}

/// The month first: it matters longer.
fn periods(queue: &Queue, limits: Limits) -> Result<[Period; 2], String> {
    let (today, month) = totals(queue)?;
    Ok([
        Period {
            whose: "this month's",
            spent: month,
            limit: limits.month,
            setting: MONTHLY,
            until: "next month",
            format: "%Y-%m",
        },
        Period {
            whose: "today's",
            spent: today,
            limit: limits.day,
            setting: DAILY,
            until: "tomorrow",
            format: "%Y-%m-%d",
        },
    ])
}

/// The limit that is used up now, if there is one.
pub fn reached(queue: &Queue, limits: Limits) -> Result<Option<Reached>, String> {
    let periods = periods(queue, limits)?;
    let Some(period) = periods.iter().find(|period| period.spent >= period.limit) else {
        return Ok(None);
    };
    let Period {
        whose,
        limit,
        setting: name,
        until,
        ..
    } = period;
    let used_up = format!("{whose} spending limit of ${limit:.2} is used up");
    Ok(Some(Reached {
        reason: format!("{used_up}. Try again {until}, or raise {name}"),
        news: format!(
            "I am pausing: {used_up}. Watches and reviews go on {until}, and until then I cannot \
             answer questions. To go on now, raise {name}. /spending shows where it went."
        ),
        key: period.key(queue)?,
    }))
}

/// Whether work that nobody waits for has to pause.
pub fn paused(queue: &Queue) -> Result<bool, String> {
    Ok(reached(queue, Limits::from_settings()?)?.is_some())
}

/// Limits that are nearly used up, as key and text.
fn warnings(queue: &Queue, limits: Limits) -> Result<Vec<(String, String)>, String> {
    periods(queue, limits)?
        .iter()
        .filter(|period| period.spent >= period.limit * WARN_AT)
        .map(|period| {
            let text = format!(
                "${:.2} of {} spending limit of ${:.2} is spent. When it is used up I pause until \
                 {}. /spending shows where it went, and {} raises it.",
                period.spent, period.whose, period.limit, period.until, period.setting
            );
            Ok((format!("warned {}", period.key(queue)?), text))
        })
        .collect()
}

/// What to tell the owner about the limits, and the key to mark it with.
pub fn unsent_news(queue: &Queue, limits: Limits) -> Result<Option<(String, String)>, String> {
    // Once she pauses, a warning is no use any more.
    let news = match reached(queue, limits)? {
        Some(reached) => vec![(reached.key, reached.news)],
        None => warnings(queue, limits)?,
    };
    for (key, text) in news {
        let told: Option<bool> = queue
            .conn
            .query_row(
                "SELECT 1 FROM spending_news WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)?;
        if told.is_none() {
            return Ok(Some((key, text)));
        }
    }
    Ok(None)
}

pub fn mark_sent(queue: &Queue, key: &str) -> Result<(), String> {
    queue
        .conn
        .execute(
            "INSERT OR IGNORE INTO spending_news (key) VALUES (?1)",
            params![key],
        )
        .map_err(db)?;
    Ok(())
}

/// Today and this month against the limits, on one line.
pub fn summary(queue: &Queue, limits: Limits) -> Result<String, String> {
    let (today, month) = totals(queue)?;
    Ok(format!(
        "Spent today: ${today:.2} of ${:.2}. This month: ${month:.2} of ${:.2}.",
        limits.day, limits.month
    ))
}

/// Where this month's money went.
pub fn overview(queue: &Queue, limits: Limits) -> Result<String, String> {
    let mut lines = vec![summary(queue, limits)?];
    if let Some(reached) = reached(queue, limits)? {
        lines.push(format!("Paused: {}.", reached.reason));
    }

    let mut unpriced = 0;
    let mut statement = queue
        .conn
        .prepare(
            "SELECT kind, sum(cost_usd), sum(calls), sum(unpriced) FROM spending
             WHERE day >= date('now', 'localtime', 'start of month')
             GROUP BY kind ORDER BY 2 DESC, kind",
        )
        .map_err(db)?;
    let kinds = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, u32>(2)?,
                row.get::<_, u32>(3)?,
            ))
        })
        .map_err(db)?;
    for (index, kind) in kinds.enumerate() {
        let (kind, cost, calls, without_price) = kind.map_err(db)?;
        if index == 0 {
            lines.push("\nThis month, by kind:".to_owned());
        }
        let name = match kind.as_str() {
            "ask" => "questions",
            "investigate" => "investigations",
            "watch" => "watches",
            "review" => "reviews",
            "trigger" => "triggers",
            _ => "looking back on jobs",
        };
        lines.push(format!("${cost:.4}  {name} ({calls} model calls)"));
        unpriced += without_price;
    }

    // Looking back on a job counts as part of that job.
    let mut statement = queue
        .conn
        .prepare(
            "SELECT kind = 'watch' AS is_watch, source, sum(cost_usd) AS cost,
                    CASE WHEN kind = 'watch'
                         THEN (SELECT request FROM watches WHERE id = source)
                         ELSE (SELECT request FROM jobs WHERE id = source) END
             FROM spending WHERE day >= date('now', 'localtime', 'start of month')
             GROUP BY is_watch, source HAVING cost > 0 ORDER BY cost DESC, source LIMIT ?1",
        )
        .map_err(db)?;
    let sources = statement
        .query_map(params![MOST_EXPENSIVE], |row| {
            Ok((
                row.get::<_, bool>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(db)?;
    for (index, source) in sources.enumerate() {
        let (is_watch, id, cost, request) = source.map_err(db)?;
        if index == 0 {
            lines.push("\nMost expensive this month:".to_owned());
        }
        let what = if is_watch { "watch" } else { "job" };
        let request = request.as_deref().map_or("(removed)".to_owned(), one_line);
        lines.push(format!("${cost:.4}  {what} {id}: {request}"));
    }

    if unpriced > 0 {
        lines.push(format!(
            "\nThe provider named no price for {unpriced} model call(s). They are not in these \
             sums, and the limits cannot stop them. Set a limit at the provider."
        ));
    }
    Ok(lines.join("\n"))
}

fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= REQUEST_CHARS {
        return line;
    }
    let kept: String = line.chars().take(REQUEST_CHARS).collect();
    format!("{kept}...")
}

#[cfg(test)]
mod tests {
    use super::{Limits, mark_sent, overview, reached, record, totals, unsent_news};
    use crate::jobs::queue::tests::memory_queue;
    use crate::jobs::queue::{Job, Kind, Queue};

    const LIMITS: Limits = Limits {
        day: 1.0,
        month: 3.0,
    };

    fn job(queue: &Queue, request: &str, kind: Kind) -> Job {
        let id = queue.enqueue(request, kind).expect("enqueue");
        queue.get(id).expect("get").expect("a job")
    }

    /// Moves everything spent so far to another day.
    fn move_to(queue: &Queue, day: &str) {
        queue
            .conn
            .execute(
                &format!("UPDATE spending SET day = date('now', 'localtime', {day})"),
                [],
            )
            .expect("move");
    }

    #[test]
    fn a_limit_is_reached_and_ends_with_its_period() {
        let queue = memory_queue();
        let job = job(&queue, "disk?", Kind::Ask);
        record(&queue, &job, false, Some(0.6)).expect("record");
        assert_eq!(reached(&queue, LIMITS), Ok(None));
        record(&queue, &job, true, Some(0.4)).expect("record");
        let today = reached(&queue, LIMITS).expect("reads").expect("reached");
        assert!(today.reason.contains("today's spending limit of $1.00"));

        // Raising the limit helps at once, and reaching it again is news.
        let raised = Limits { day: 1.5, ..LIMITS };
        assert_eq!(reached(&queue, raised), Ok(None));
        record(&queue, &job, false, Some(0.5)).expect("record");
        let again = reached(&queue, raised).expect("reads").expect("reached");
        assert_ne!(again.key, today.key);

        // Last month's money is no concern of this month.
        move_to(&queue, "'start of month', '-1 day'");
        assert_eq!(totals(&queue), Ok((0.0, 0.0)));
        assert_eq!(reached(&queue, LIMITS), Ok(None));
    }

    #[test]
    fn the_month_counts_every_day_of_it() {
        let queue = memory_queue();
        let job = job(&queue, "disk?", Kind::Ask);
        record(&queue, &job, false, Some(2.9)).expect("record");
        move_to(&queue, "'start of month'");
        record(&queue, &job, false, Some(0.1)).expect("record");
        let month = reached(&queue, LIMITS).expect("reads").expect("reached");
        assert!(month.reason.contains("this month's"), "{month:?}");
    }

    #[test]
    fn news_is_marked_once() {
        let queue = memory_queue();
        mark_sent(&queue, "2026-12-23 5").expect("mark");
        mark_sent(&queue, "2026-12-23 5").expect("twice is fine");
    }

    #[test]
    fn each_limit_warns_once_before_it_is_used_up() {
        let queue = memory_queue();
        let job = job(&queue, "disk?", Kind::Ask);
        let news = |limits| {
            let (key, text) = unsent_news(&queue, limits).expect("reads")?;
            mark_sent(&queue, &key).expect("mark");
            Some(text)
        };
        record(&queue, &job, false, Some(0.79)).expect("record");
        assert_eq!(news(LIMITS), None);
        record(&queue, &job, false, Some(0.02)).expect("record");
        let warning = news(LIMITS).expect("a warning");
        assert!(warning.starts_with("$0.81 of today's spending limit of $1.00"));
        assert_eq!(news(LIMITS), None, "warned twice");

        // The other limit has a warning of its own.
        let tight = Limits {
            month: 0.9,
            ..LIMITS
        };
        assert!(news(tight).expect("a warning").contains("this month's"));
        assert_eq!(news(tight), None);

        // Used up is other news, and past it there is nothing to warn about.
        record(&queue, &job, false, Some(0.3)).expect("record");
        assert!(news(LIMITS).expect("news").starts_with("I am pausing"));
        assert_eq!(news(LIMITS), None);
    }

    #[test]
    fn the_overview_names_what_cost_most() {
        let queue = memory_queue();
        let ask = job(&queue, "how full\nis the disk?", Kind::Ask);
        let long = job(&queue, "why is it slow", Kind::Investigate);
        let mut check = job(&queue, "is it up", Kind::Watch);
        check.watch_id = Some(7);
        record(&queue, &ask, false, Some(0.01)).expect("record");
        record(&queue, &ask, true, Some(0.02)).expect("record");
        record(&queue, &long, false, Some(0.5)).expect("record");
        record(&queue, &long, false, None).expect("record");
        record(&queue, &long, false, Some(f64::NAN)).expect("record");
        record(&queue, &check, false, Some(0.1)).expect("record");

        let text = overview(&queue, LIMITS).expect("overview");
        for line in [
            "Spent today: $0.63 of $1.00. This month: $0.63 of $3.00.",
            "$0.5000  investigations (3 model calls)",
            "$0.0200  looking back on jobs (1 model calls)",
            "$0.5000  job 2: why is it slow",
            "$0.1000  watch 7: (removed)",
            "$0.0300  job 1: how full is the disk?",
            "no price for 2 model call(s)",
        ] {
            assert!(text.contains(line), "no '{line}' in:\n{text}");
        }
        assert!(!text.contains("Paused"));
    }
}
