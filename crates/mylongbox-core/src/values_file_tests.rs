//! Tests of adding values from a file.

use crate::model::*;
use crate::{
    Amount, Currency, Database, Date, Error, IssueNumber, MAX_VALUE_SOURCE, ValueOutcome,
    ValuesFile, ValuesReport,
};

fn db() -> Database {
    Database::open_in_memory().unwrap()
}

fn day(text: &str) -> Date {
    text.parse().unwrap()
}

const TODAY: &str = "2026-12-26";

/// One copy each of issues 1..=n of a comic series.
fn copies(db: &Database, name: &str, n: u32) -> Vec<CopyId> {
    let mut fields = SeriesFields::new(name, Category::Comic);
    fields.start_year = Some(1963);
    let series = db.create_series(&fields).unwrap();
    (1..=n)
        .map(|i| {
            let issue = db
                .create_issue(
                    series,
                    &IssueFields::new(Some(IssueNumber::new(&i.to_string()).unwrap())),
                )
                .unwrap();
            let edition = db.create_edition(issue, &EditionFields::default()).unwrap();
            db.create_copy(edition, &CopyFields::default()).unwrap()
        })
        .collect()
}

fn id(db: &Database, copy: CopyId) -> String {
    db.copy(copy).unwrap().uuid.to_string()
}

fn file(text: &str) -> ValuesFile {
    ValuesFile::from_csv(text.as_bytes()).unwrap()
}

fn update(db: &Database, text: &str) -> ValuesReport {
    db.update_values_from_file(&file(text), day(TODAY)).unwrap()
}

fn outcomes(report: &ValuesReport) -> Vec<ValueOutcome> {
    report.rows.iter().map(|r| r.outcome.clone()).collect()
}

/// A copy's values as (date, units, currency code, source).
fn values(db: &Database, copy: CopyId) -> Vec<(String, i64, &'static str, String)> {
    db.values(copy)
        .unwrap()
        .into_iter()
        .map(|v| {
            (
                v.date.to_string(),
                v.value.units(),
                v.value.currency().code(),
                v.source,
            )
        })
        .collect()
}

#[test]
fn each_row_adds_a_value_to_its_copy() {
    let db = db();
    let c = copies(&db, "Amazing Spider-Man", 2);
    let text = format!(
        "Copy ID,Date,Value,Currency,Source\n\
         {},2026-12-25,3600.00,USD,\"Sold listings, high end of range $2,464-$3,600\"\n\
         {},2026-12-25,\"$1,020.50\",,eBay sold\n",
        id(&db, c[0]),
        id(&db, c[1])
    );
    let report = update(&db, &text);
    assert_eq!(
        outcomes(&report),
        [ValueOutcome::Added, ValueOutcome::Added]
    );
    assert_eq!(report.added(), 2);
    assert_eq!(report.rows[0].line, 2);
    assert_eq!(report.rows[0].label, "Amazing Spider-Man (1963 series) #1");
    assert_eq!(
        values(&db, c[0]),
        [(
            "2026-12-25".to_owned(),
            360_000,
            "USD",
            "Sold listings, high end of range $2,464-$3,600".to_owned()
        )]
    );
    assert_eq!(
        values(&db, c[1]),
        [(
            "2026-12-25".to_owned(),
            102_050,
            "USD",
            "eBay sold".to_owned()
        )]
    );
}

#[test]
fn earlier_values_are_kept_and_the_newest_is_current() {
    let db = db();
    let c = copies(&db, "X-Men", 1)[0];
    db.add_value(
        c,
        day("2026-10-13"),
        Amount::new(Currency::Usd, 300_000),
        "",
    )
    .unwrap();
    let text = format!("Copy ID,Date,Value\n{},2026-12-25,3600\n", id(&db, c));
    update(&db, &text);
    let got = values(&db, c);
    assert_eq!(got.len(), 2);
    assert_eq!(
        got[0],
        ("2026-10-13".to_owned(), 300_000, "USD", String::new())
    );
    assert_eq!(got[1].1, 360_000);
}

#[test]
fn reading_a_file_twice_adds_nothing_the_second_time() {
    let db = db();
    let c = copies(&db, "X-Men", 2);
    let text = format!(
        "Copy ID,Date,Value,Source\n{},2026-12-25,10,guide\n{},2026-12-25,20,guide\n",
        id(&db, c[0]),
        id(&db, c[1])
    );
    assert_eq!(update(&db, &text).added(), 2);
    let again = update(&db, &text);
    assert_eq!(
        outcomes(&again),
        [ValueOutcome::AlreadyRecorded, ValueOutcome::AlreadyRecorded]
    );
    assert_eq!(values(&db, c[0]).len(), 1);
    // Another amount, date, or source is another entry.
    let other = format!(
        "Copy ID,Date,Value,Source\n{0},2026-12-25,11,guide\n{0},2026-12-26,10,guide\n\
         {0},2026-12-25,10,other\n",
        id(&db, c[0])
    );
    assert_eq!(update(&db, &other).added(), 3);
}

#[test]
fn a_row_repeated_in_one_file_is_added_once() {
    let db = db();
    let c = copies(&db, "X-Men", 1)[0];
    let text = format!(
        "Copy ID,Date,Value\n{0},2026-12-25,10\n{0},2026-12-25,10.00\n",
        id(&db, c)
    );
    assert_eq!(
        outcomes(&update(&db, &text)),
        [ValueOutcome::Added, ValueOutcome::AlreadyRecorded]
    );
    assert_eq!(values(&db, c).len(), 1);
}

#[test]
fn a_row_with_no_date_is_dated_today() {
    let db = db();
    let c = copies(&db, "X-Men", 2);
    let text = format!(
        "Copy ID,Value,Date\n{},10,\n{},5\n",
        id(&db, c[0]),
        id(&db, c[1])
    );
    assert_eq!(update(&db, &text).added(), 2);
    assert_eq!(values(&db, c[0])[0].0, TODAY);
    assert_eq!(values(&db, c[1])[0].0, TODAY);
}

#[test]
fn other_currencies_are_read() {
    let db = db();
    let c = copies(&db, "X-Men", 2);
    let text = format!(
        "Copy ID,Value,Currency\n{},0.5,xau\n{},0.00012345,BTC\n",
        id(&db, c[0]),
        id(&db, c[1])
    );
    assert_eq!(update(&db, &text).added(), 2);
    assert_eq!(
        (values(&db, c[0])[0].1, values(&db, c[0])[0].2),
        (5000, "XAU")
    );
    assert_eq!(
        (values(&db, c[1])[0].1, values(&db, c[1])[0].2),
        (12_345, "BTC")
    );
}

#[test]
fn rows_that_cannot_be_used_are_reported_and_the_rest_added() {
    let db = db();
    let c = copies(&db, "X-Men", 6);
    db.trash_copy(c[1]).unwrap();
    let long = "x".repeat(MAX_VALUE_SOURCE + 1);
    let text = format!(
        "Copy ID,Date,Value,Currency,Source\n\
         {a},2026-12-25,10,,\n\
         {trashed},2026-12-25,10,,\n\
         00000000-0000-4000-8000-000000000000,2026-12-25,10,,\n\
         not an id,2026-12-25,10,,\n\
         ,2026-12-25,10,,\n\
         {b},2026-12-25,,,\n\
         {c},25/12/2026,10,,\n\
         {d},2026-12-25,ten,,\n\
         {d},2026-12-25,-10,,\n\
         {d},2026-12-25,10,EUR,\n\
         {d},2026-12-25,10.001,,\n\
         {e},2026-12-25,10,,{long}\n",
        a = id(&db, c[0]),
        trashed = id(&db, c[1]),
        b = id(&db, c[2]),
        c = id(&db, c[3]),
        d = id(&db, c[4]),
        e = id(&db, c[5]),
    );
    let report = update(&db, &text);
    let got = outcomes(&report);
    assert_eq!(got[0], ValueOutcome::Added);
    assert_eq!(got[1], ValueOutcome::InTrash);
    assert_eq!(got[2], ValueOutcome::UnknownCopy);
    assert_eq!(got[5], ValueOutcome::NoValue);
    for at in [3, 4, 6, 7, 8, 9, 10, 11] {
        assert!(
            matches!(got[at], ValueOutcome::Problem(_)),
            "row {at}: {:?}",
            got[at]
        );
    }
    assert_eq!(report.added(), 1);
    assert_eq!(report.rows[1].label, "X-Men (1963 series) #2");
    assert_eq!(report.rows[2].label, "00000000-0000-4000-8000-000000000000");
    assert_eq!(report.rows[11].line, 13);
    for copy in &c[1..] {
        assert!(values(&db, *copy).is_empty());
    }
}

#[test]
fn a_check_adds_nothing() {
    let db = db();
    let c = copies(&db, "X-Men", 1)[0];
    let text = format!("Copy ID,Value\n{},10\n", id(&db, c));
    let report = db.check_file_values(&file(&text), day(TODAY)).unwrap();
    assert_eq!(outcomes(&report), [ValueOutcome::Added]);
    assert!(values(&db, c).is_empty());
}

#[test]
fn a_run_dropped_unfinished_is_undone() {
    let db = db();
    let c = copies(&db, "X-Men", 3);
    let text = format!(
        "Copy ID,Value\n{},10\n{},10\n{},10\n",
        id(&db, c[0]),
        id(&db, c[1]),
        id(&db, c[2])
    );
    let file = file(&text);
    let mut run = db.start_values().unwrap();
    assert!(!db.add_file_values(&mut run, &file, day(TODAY), 2).unwrap());
    assert_eq!(run.rows_done(), 2);
    drop(run);
    assert!(values(&db, c[0]).is_empty());

    let mut run = db.start_values().unwrap();
    assert!(!db.add_file_values(&mut run, &file, day(TODAY), 2).unwrap());
    assert!(db.add_file_values(&mut run, &file, day(TODAY), 2).unwrap());
    assert_eq!(run.finish().unwrap().added(), 3);
    assert_eq!(values(&db, c[2]).len(), 1);
}

#[test]
fn columns_are_found_by_name_and_others_ignored() {
    let db = db();
    let c = copies(&db, "X-Men", 1)[0];
    let text = format!(
        "Series;Issue; value ;COPY ID;Notes\nX-Men;1;12,50;{};anything\n\n",
        id(&db, c)
    );
    let report = update(&db, &text);
    assert_eq!(outcomes(&report), [ValueOutcome::Added]);
    assert_eq!(values(&db, c)[0].1, 1250);
}

#[test]
fn a_source_is_stored_on_one_line_without_its_guard() {
    let db = db();
    let c = copies(&db, "X-Men", 2);
    let text = format!(
        "Copy ID,Value,Source\n{},10,\"  eBay\r\n sold\t(3\u{0}sales) \"\n{},10,'=SUM(A1)\n",
        id(&db, c[0]),
        id(&db, c[1])
    );
    assert_eq!(update(&db, &text).added(), 2);
    assert_eq!(values(&db, c[0])[0].3, "eBay sold (3 sales)");
    assert_eq!(values(&db, c[1])[0].3, "=SUM(A1)");
}

#[test]
fn a_file_without_the_needed_columns_is_refused() {
    for text in [
        "Copy ID,Current Value\nx,1\n",
        "Value,Date\n1,2026-12-25\n",
        "Series,Issue\nX-Men,1\n",
    ] {
        assert!(matches!(
            ValuesFile::from_csv(text.as_bytes()),
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(ValuesFile::from_csv(b""), Err(Error::Invalid(_))));
    let only_header = file("Copy ID,Value\n");
    assert!(only_header.is_empty());
    assert_eq!(only_header.len(), 0);
}

#[test]
fn an_archive_or_a_collection_is_refused_by_name() {
    let dir = std::env::temp_dir().join(format!("mylongbox-values-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let zip = dir.join("export.zip");
    std::fs::write(&zip, b"PK\x03\x04rest of an archive").unwrap();
    let sqlite = dir.join("collection.sqlite");
    std::fs::write(&sqlite, b"SQLite format 3\0and more").unwrap();
    let csv = dir.join("values.csv");
    std::fs::write(&csv, b"Copy ID,Value\nabc,1\n").unwrap();
    for (path, word) in [(&zip, "archive"), (&sqlite, "whole collection")] {
        match ValuesFile::open(path) {
            Err(Error::Invalid(why)) => assert!(why.contains(word), "{why}"),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(ValuesFile::open(&csv).unwrap().len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}
