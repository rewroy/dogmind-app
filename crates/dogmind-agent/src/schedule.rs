//! The tasks the person sets: what to do, in which folder, and when, once or again and again. The window keeps them, shows them and starts a session for each when its time
//! comes; here is when that is, and how they are kept. They outlive the app, unlike a session's own waits (`background`).
//!
//! A task's words are the person's as a conversation's are, so the file is sealed when conversations are (`conversation_key`), as the notes are. Times are the clock on the
//! wall: a task at 9 is at 9 on either side of a change of the clocks.

use std::path::{Path, PathBuf};

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};

use crate::conversation_key::Policy;

pub const FOLDER: &str = "tasks";
const FILE: &str = "tasks.json";
/// How a moment is kept.
const MOMENT: &str = "%Y-%m-%dT%H:%M";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    Once,
    Hourly,
    Daily,
    /// Monday to Friday.
    Weekdays,
    Weekly,
    /// A month that has no such day has it on its last.
    Monthly,
}

/// How a run went, as far as is known: one that says `Started` with no run under way was cut short, as the app was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    Started,
    Done,
    Failed,
    Stopped,
    NoFolder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub at: String,
    /// The conversation it was, once that has a file.
    #[serde(default)]
    pub session: Option<PathBuf>,
    pub how: How,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub name: String,
    pub prompt: String,
    pub workspace: PathBuf,
    pub repeat: Repeat,
    /// The day of a task that is done once.
    #[serde(default)]
    pub date: Option<NaiveDay>,
    /// The day of the week, from 0 for Monday.
    #[serde(default)]
    pub weekday: u32,
    /// The day of the month, from 1.
    #[serde(default)]
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub on: bool,
    /// When it is next to run, as it was last worked out: one that has gone by, as the app was closed, is due.
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    pub last: Option<Run>,
}

/// A day, as `2026-12-23`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NaiveDay(NaiveDate);

impl NaiveDay {
    /// A day as a person writes it: `2026-12-23`, `2026/12/23`, or `12/23` for the next one there is.
    pub fn parse(text: &str, today: NaiveDate) -> Option<NaiveDay> {
        let parts: Vec<u32> = plain_digits(text).split(['-', '/', '.']).map(|part| part.trim().parse().ok()).collect::<Option<_>>()?;
        match parts[..] {
            [year, month, day] => NaiveDate::from_ymd_opt(year as i32, month, day),
            [month, day] => NaiveDate::from_ymd_opt(today.year(), month, day).filter(|date| *date >= today).or_else(|| NaiveDate::from_ymd_opt(today.year() + 1, month, day)),
            _ => None,
        }.map(NaiveDay)
    }
}

impl TryFrom<String> for NaiveDay {
    type Error = String;

    fn try_from(text: String) -> Result<NaiveDay, String> {
        NaiveDate::parse_from_str(&text, "%Y-%m-%d").map(NaiveDay).map_err(|error| format!("{text}: {error}"))
    }
}

impl From<NaiveDay> for String {
    fn from(day: NaiveDay) -> String {
        day.to_string()
    }
}

impl std::fmt::Display for NaiveDay {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}", self.0.format("%Y-%m-%d"))
    }
}

/// The digits and marks of a Japanese keyboard's wide letters, as the plain ones.
fn plain_digits(text: &str) -> String {
    text.trim().chars().map(|letter| match letter {
        '０'..='９' | '：' | '／' | '－' | '．' => char::from_u32(letter as u32 - 0xFEE0).unwrap_or(letter),
        _ => letter,
    }).collect()
}

/// A number as a person writes it, within these bounds.
pub fn parse_number(text: &str, from: u32, to: u32) -> Option<u32> {
    plain_digits(text).parse().ok().filter(|number| (from..=to).contains(number))
}

/// A time of the day as a person writes it: `9:00`, `09:00`, or `9`.
pub fn parse_time(text: &str) -> Option<(u32, u32)> {
    let text = plain_digits(text);
    let (hour, minute) = text.split_once(':').unwrap_or((&text, "0"));
    Some((parse_number(hour, 0, 23)?, parse_number(minute, 0, 59)?))
}

/// A day and a time of the clock on the wall.
pub type Moment = NaiveDateTime;

/// The clock on the wall.
pub fn now() -> NaiveDateTime {
    chrono::Local::now().naive_local()
}

pub fn moment(at: NaiveDateTime) -> String {
    at.format(MOMENT).to_string()
}

/// An id no task has: the time it was made, in milliseconds.
pub fn new_id(tasks: &[Task]) -> u64 {
    let made = chrono::Local::now().timestamp_millis().max(1) as u64;
    tasks.iter().map(|task| task.id + 1).max().unwrap_or(0).max(made)
}

impl Task {
    /// The first time after `now` that is one of this task's; none for one whose only time has gone by.
    pub fn next_after(&self, now: NaiveDateTime) -> Option<NaiveDateTime> {
        let time = NaiveTime::from_hms_opt(self.hour, self.minute, 0)?;
        match self.repeat {
            Repeat::Once => self.date.map(|date| date.0.and_time(time)).filter(|at| *at > now),
            Repeat::Hourly => {
                let at = now.date().and_hms_opt(now.hour(), self.minute, 0)?;
                Some(if at > now { at } else { at + Duration::hours(1) })
            }
            _ => now.date().iter_days().take(62).filter(|date| self.is_on(*date)).map(|date| date.and_time(time)).find(|at| *at > now),
        }
    }

    fn is_on(&self, date: NaiveDate) -> bool {
        match self.repeat {
            Repeat::Weekdays => date.weekday().num_days_from_monday() < 5,
            Repeat::Weekly => date.weekday().num_days_from_monday() == self.weekday,
            Repeat::Monthly => date.day() == self.day || date.day() < self.day && date.succ_opt().is_some_and(|next| next.day() == 1),
            _ => true,
        }
    }

    pub fn is_due(&self, now: NaiveDateTime) -> bool {
        self.on && self.next.as_deref().and_then(|next| NaiveDateTime::parse_from_str(next, MOMENT).ok()).is_some_and(|next| next <= now)
    }

    /// When it is next to run, worked out from now: times that went by are not made up for. One with no time left is off.
    pub fn plan(&mut self, now: NaiveDateTime) {
        self.next = self.next_after(now).filter(|_| self.on).map(moment);
        self.on = self.next.is_some();
    }
}

fn file_in(data: &Path) -> PathBuf {
    data.join(FOLDER).join(FILE)
}

/// The tasks kept: none where there is no file. One that cannot be read is an error, and is not to be written over.
pub fn load(data: &Path) -> Result<Vec<Task>, String> {
    let file = file_in(data);
    let text = crate::memory::text_of(&file).map_err(|error| format!("{}: {error}", file.display()))?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", file.display()))
}

pub fn save(data: &Path, tasks: &[Task], policy: &Policy) -> Result<(), String> {
    let text = serde_json::to_string_pretty(tasks).map_err(|error| error.to_string())?;
    crate::memory::write_text(&file_in(data), &text, policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, MOMENT).unwrap()
    }

    fn task(repeat: Repeat) -> Task {
        Task { id: 1, name: "a".into(), prompt: "b".into(), workspace: "C:/w".into(), repeat, date: None, weekday: 0, day: 1, hour: 9, minute: 0, on: true, next: None, last: None }
    }

    fn next(task: &Task, now: &str) -> String {
        task.next_after(at(now)).map_or("never".into(), moment)
    }

    #[test]
    fn the_next_time_is_the_first_after_now() {
        // (2026-12-22 is a Tuesday)
        let daily = task(Repeat::Daily);
        assert_eq!([next(&daily, "2026-12-22T08:59"), next(&daily, "2026-12-22T09:00")], ["2026-12-22T09:00", "2026-12-23T09:00"]);
        let weekdays = task(Repeat::Weekdays);
        assert_eq!(next(&weekdays, "2026-12-25T10:00"), "2026-12-28T09:00", "from Friday to Monday");
        let weekly = Task { weekday: 6, ..task(Repeat::Weekly) };
        assert_eq!(next(&weekly, "2026-12-22T10:00"), "2026-12-27T09:00");
        let hourly = Task { minute: 30, ..task(Repeat::Hourly) };
        assert_eq!([next(&hourly, "2026-12-22T23:29"), next(&hourly, "2026-12-22T23:30")], ["2026-12-22T23:30", "2026-12-23T00:30"]);
        let once = Task { date: NaiveDay::parse("2026-12-23", now().date()), ..task(Repeat::Once) };
        assert_eq!([next(&once, "2026-12-22T10:00"), next(&once, "2026-12-23T09:00")], ["2026-12-23T09:00", "never"]);
    }

    #[test]
    fn a_month_without_the_day_has_it_on_its_last() {
        let monthly = Task { day: 31, ..task(Repeat::Monthly) };
        assert_eq!([next(&monthly, "2027-01-31T08:00"), next(&monthly, "2027-01-31T09:00"), next(&monthly, "2028-02-01T00:00"), next(&monthly, "2027-04-02T00:00")],
                   ["2027-01-31T09:00", "2027-02-28T09:00", "2028-02-29T09:00", "2027-04-30T09:00"]);
        assert_eq!(next(&Task { day: 1, ..monthly }, "2027-01-31T10:00"), "2027-02-01T09:00");
    }

    #[test]
    fn what_was_missed_is_due_once_and_the_plan_goes_on_from_now() {
        let mut daily = task(Repeat::Daily);
        daily.plan(at("2026-12-18T12:00"));
        assert!(!daily.is_due(at("2026-12-19T08:59")) && daily.is_due(at("2026-12-22T10:00")));
        daily.plan(at("2026-12-22T10:00"));
        assert!(!daily.is_due(at("2026-12-22T10:00")));
        assert_eq!(daily.next.as_deref(), Some("2026-12-23T09:00"));
        daily.on = false;
        daily.plan(at("2026-12-22T10:00"));
        assert!(daily.next.is_none() && !daily.is_due(at("2027-12-22T10:00")));
        let mut once = Task { date: NaiveDay::parse("2026-12-22", now().date()), ..task(Repeat::Once) };
        once.plan(at("2026-12-22T09:00"));
        assert!(!once.on, "its only time has gone by");
    }

    #[test]
    fn times_and_days_are_read_as_people_write_them() {
        assert_eq!(["9", "9:05", "09:00", " ２１：３０ "].map(parse_time), [Some((9, 0)), Some((9, 5)), Some((9, 0)), Some((21, 30))]);
        assert_eq!(["", "24:00", "9:60", "nine", "-1"].map(parse_time), [None; 5]);
        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let day = |text: &str| NaiveDay::parse(text, today).map(|day| day.to_string());
        assert_eq!(["2026-12-23", "2026/12/3", "12/23", "1/5"].map(day), [Some("2026-12-23".into()), Some("2026-12-03".into()), Some("2026-12-23".into()), Some("2027-01-05".into())]);
        assert_eq!(["2026-02-30", "tomorrow", "13/1", ""].map(day), [None, None, None, None]);
    }

    #[test]
    fn tasks_are_kept_and_a_file_that_cannot_be_read_is_an_error() {
        let data = tempfile::tempdir().unwrap();
        assert!(load(data.path()).unwrap().is_empty());
        let mut kept = Task { date: NaiveDay::parse("2026-12-23", now().date()), last: Some(Run { at: "2026-12-22T09:00".into(), session: None, how: How::Done }), ..task(Repeat::Once) };
        kept.plan(at("2026-12-22T10:00"));
        save(data.path(), std::slice::from_ref(&kept), &Policy::off()).unwrap();
        assert_eq!(load(data.path()).unwrap(), [kept.clone()]);
        assert!(new_id(&[kept]) > 1);
        std::fs::write(file_in(data.path()), "[{").unwrap();
        assert!(load(data.path()).is_err());
        assert!(save(data.path(), &[], &Policy::locked()).is_err(), "nothing is written while the key is locked");
    }
}
