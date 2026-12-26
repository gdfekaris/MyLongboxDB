//! Values from a file: a CSV naming copies by their ids, each row a
//! dated value to add to that copy's history.
//!
//! The file is whatever a spreadsheet or another program wrote, so every
//! row is checked and a row that cannot be used is reported, not fatal.
//! Nothing a copy already has is changed: a row adds one entry, and a
//! row whose entry is already there adds nothing, so reading a file
//! twice does not double the history.

use std::io::Read;

use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::date::Date;
use crate::db::Database;
use crate::error::{Error, Result};
use crate::import::{ImportSource, MAX_CSV_BYTES, is_constraint, money, unguarded};
use crate::model::{CopyId, RowUuid};

/// The longest source a row may give, in characters.
pub const MAX_VALUE_SOURCE: usize = 500;

/// The columns read, by name; any other column is ignored.
const COPY_ID: &str = "Copy ID";
const DATE: &str = "Date";
const VALUE: &str = "Value";
const CURRENCY: &str = "Currency";
const SOURCE: &str = "Source";

/// One row as written, before any of it is checked.
#[derive(Debug)]
struct Row {
    line: usize,
    copy: String,
    date: String,
    value: String,
    currency: String,
    source: String,
}

/// A file of values to add.
#[derive(Debug)]
pub struct ValuesFile {
    rows: Vec<Row>,
}

impl ValuesFile {
    /// A CSV file's contents. It needs a `Copy ID` and a `Value` column;
    /// `Date`, `Currency`, and `Source` are read when present.
    pub fn from_csv(bytes: &[u8]) -> Result<Self> {
        let source = ImportSource::from_csv(bytes)?;
        let column = |name: &str| {
            source
                .headers()
                .iter()
                .position(|h| h.eq_ignore_ascii_case(name))
        };
        let (Some(copy), Some(value)) = (column(COPY_ID), column(VALUE)) else {
            return Err(Error::Invalid(
                "the file is not a values file: it needs a column named Copy ID and \
                 a column named Value"
                    .into(),
            ));
        };
        let (date, currency, text) = (column(DATE), column(CURRENCY), column(SOURCE));
        let rows = source
            .lined_rows()
            .map(|(line, cells)| {
                let cell = |at: Option<usize>| {
                    // A cell guarded against a spreadsheet reading it as
                    // a formula is read without its guard.
                    at.and_then(|i| cells.get(i))
                        .map_or_else(String::new, |c| unguarded(c.trim()).to_owned())
                };
                Row {
                    line,
                    copy: cell(Some(copy)),
                    date: cell(date),
                    value: cell(Some(value)),
                    currency: cell(currency),
                    source: cell(text),
                }
            })
            .collect();
        Ok(Self { rows })
    }

    /// The file at `path`. A full export and a collection file are
    /// refused by name, as the files most often picked here by mistake.
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let mut file = std::fs::File::open(path)?;
        let mut magic = Vec::new();
        (&mut file).take(16).read_to_end(&mut magic)?;
        if magic.starts_with(crate::store::ZIP_HEADER) {
            return Err(Error::Invalid(
                "this file is an archive, such as a full export, not a values file".into(),
            ));
        }
        if magic == crate::store::SQLITE_HEADER {
            return Err(Error::Invalid(
                "this file is a whole collection, not a values file".into(),
            ));
        }
        let mut bytes = magic;
        // A file too large is refused without reading it all.
        file.take(MAX_CSV_BYTES + 1).read_to_end(&mut bytes)?;
        Self::from_csv(&bytes)
    }

    /// How many rows the file holds.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// What would happen, or happened, to one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValueOutcome {
    Added,
    /// The copy already has this value on this date from this source.
    AlreadyRecorded,
    /// The row's value cell is blank, as in a list only partly filled in.
    NoValue,
    /// No copy in the collection has the row's id.
    UnknownCopy,
    /// The row's copy is in Trash.
    InTrash,
    /// The row cannot be used; the text says why.
    Problem(String),
}

/// One row's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueRowReport {
    /// The row's line in the file, counting the header as line 1.
    pub line: usize,
    /// The copy's book, e.g. `Amazing Spider-Man (1963 series) #121`, or
    /// the id as written when no book has it.
    pub label: String,
    pub outcome: ValueOutcome,
}

/// Every row's result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValuesReport {
    pub rows: Vec<ValueRowReport>,
}

impl ValuesReport {
    pub fn count(&self, matches: impl Fn(&ValueOutcome) -> bool) -> usize {
        self.rows.iter().filter(|r| matches(&r.outcome)).count()
    }

    pub fn added(&self) -> usize {
        self.count(|o| *o == ValueOutcome::Added)
    }
}

/// Values being added from a file. Rows are read a few at a time, so a
/// window can show progress between them, inside one transaction that
/// [`ValuesRun::finish`] commits or [`ValuesRun::abandon`] undoes; a run
/// dropped without either is undone.
pub struct ValuesRun<'db> {
    db: &'db Database,
    /// Set once the transaction is committed or undone.
    ended: bool,
    next: usize,
    report: ValuesReport,
}

impl ValuesRun<'_> {
    /// How many rows have been read.
    pub fn rows_done(&self) -> usize {
        self.next
    }

    /// Keeps every value the run added, returning what it found.
    pub fn finish(mut self) -> Result<ValuesReport> {
        self.db.conn.execute_batch("RELEASE file_values")?;
        self.ended = true;
        Ok(std::mem::take(&mut self.report))
    }

    /// Undoes every value the run added, returning what it found: a
    /// check is a run abandoned once every row is read.
    pub fn abandon(mut self) -> Result<ValuesReport> {
        self.db
            .conn
            .execute_batch("ROLLBACK TO file_values; RELEASE file_values")?;
        self.ended = true;
        Ok(std::mem::take(&mut self.report))
    }
}

impl Drop for ValuesRun<'_> {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self
                .db
                .conn
                .execute_batch("ROLLBACK TO file_values; RELEASE file_values");
        }
    }
}

/// A source as stored: on one line, with nothing that does not print.
fn clean_source(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text short enough to show in a list, on one line.
fn shortened(text: &str) -> String {
    const SHOWN: usize = 40;
    let text = clean_source(text);
    if text.chars().count() <= SHOWN {
        text
    } else {
        let start: String = text.chars().take(SHOWN).collect();
        format!("{start}\u{2026}")
    }
}

impl Database {
    /// Begins adding values from a file.
    pub fn start_values(&self) -> Result<ValuesRun<'_>> {
        self.conn.execute_batch("SAVEPOINT file_values")?;
        Ok(ValuesRun {
            db: self,
            ended: false,
            next: 0,
            report: ValuesReport::default(),
        })
    }

    /// Reads up to `limit` more rows, returning whether every row has
    /// now been read. A row with no date is dated `today`. An error
    /// means the collection itself failed, and the run should be
    /// abandoned.
    pub fn add_file_values(
        &self,
        run: &mut ValuesRun<'_>,
        file: &ValuesFile,
        today: Date,
        limit: usize,
    ) -> Result<bool> {
        let end = run.next.saturating_add(limit).min(file.rows.len());
        while run.next < end {
            let row = &file.rows[run.next];
            let (label, outcome) = self.add_file_value(row, today)?;
            run.report.rows.push(ValueRowReport {
                line: row.line,
                label,
                outcome,
            });
            run.next += 1;
        }
        Ok(run.next == file.rows.len())
    }

    /// Reads the whole file and undoes it, reporting what each row would
    /// do.
    pub fn check_file_values(&self, file: &ValuesFile, today: Date) -> Result<ValuesReport> {
        let mut run = self.start_values()?;
        match self.add_file_values(&mut run, file, today, usize::MAX) {
            Ok(_) => run.abandon(),
            Err(e) => {
                run.abandon()?;
                Err(e)
            }
        }
    }

    /// Adds the whole file's values at once and keeps them.
    pub fn update_values_from_file(&self, file: &ValuesFile, today: Date) -> Result<ValuesReport> {
        let mut run = self.start_values()?;
        match self.add_file_values(&mut run, file, today, usize::MAX) {
            Ok(_) => run.finish(),
            Err(e) => {
                run.abandon()?;
                Err(e)
            }
        }
    }

    /// One row's book and what became of it.
    fn add_file_value(&self, row: &Row, today: Date) -> Result<(String, ValueOutcome)> {
        let problem = |why: String| Ok((shortened(&row.copy), ValueOutcome::Problem(why)));
        if row.copy.is_empty() {
            return problem("the row has no Copy ID".into());
        }
        let Ok(uuid) = Uuid::parse_str(&row.copy).map(RowUuid) else {
            return problem("the Copy ID cannot be read".into());
        };
        let found: Option<(CopyId, bool)> = self
            .conn
            .query_row(
                "SELECT id, trash_id IS NOT NULL FROM copy WHERE uuid = ?1",
                [uuid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((copy, trashed)) = found else {
            return Ok((shortened(&row.copy), ValueOutcome::UnknownCopy));
        };
        let label = self.copy_label(copy)?;
        if trashed {
            return Ok((label, ValueOutcome::InTrash));
        }
        if row.value.is_empty() {
            return Ok((label, ValueOutcome::NoValue));
        }
        let problem = |why: String| Ok((label.clone(), ValueOutcome::Problem(why)));
        let Some(value) = money(&row.value, &row.currency) else {
            return problem(if row.currency.is_empty() {
                format!(
                    "the value \u{201c}{}\u{201d} cannot be read",
                    shortened(&row.value)
                )
            } else {
                format!(
                    "the value \u{201c}{}\u{201d} in \u{201c}{}\u{201d} cannot be read; \
                     the currency is USD, XAU, or BTC",
                    shortened(&row.value),
                    shortened(&row.currency)
                )
            });
        };
        let date = if row.date.is_empty() {
            today
        } else {
            match row.date.parse::<Date>() {
                Ok(date) => date,
                Err(_) => {
                    return problem(format!(
                        "the date \u{201c}{}\u{201d} cannot be read; write it as 2026-01-31",
                        shortened(&row.date)
                    ));
                }
            }
        };
        let source = clean_source(&row.source);
        if source.chars().count() > MAX_VALUE_SOURCE {
            return problem(format!(
                "the source is longer than {MAX_VALUE_SOURCE} characters"
            ));
        }
        let recorded: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM value_entry
                 WHERE copy_id = ?1 AND date = ?2 AND value_units = ?3
                   AND value_currency = ?4 AND source = ?5)",
            params![copy, date, value.units(), value.currency(), source],
            |r| r.get(0),
        )?;
        if recorded {
            return Ok((label, ValueOutcome::AlreadyRecorded));
        }
        match self.add_value(copy, date, value, &source) {
            Ok(_) => Ok((label, ValueOutcome::Added)),
            Err(Error::Sqlite(e)) if !is_constraint(&e) => Err(Error::Sqlite(e)),
            Err(e) => problem(e.to_string()),
        }
    }

    /// A copy's book as the app names it.
    fn copy_label(&self, copy: CopyId) -> Result<String> {
        let edition = self.edition(self.copy(copy)?.edition)?;
        let issue = self.issue(edition.issue)?;
        let series = self.series(issue.series)?;
        self.issue_label(&series, &issue)
    }
}
