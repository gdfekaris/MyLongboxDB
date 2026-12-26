//! Updating values from a file: every row is checked as the dialog
//! opens, what the file would do is shown, and the values are added
//! once that is accepted.
//!
//! The rows are read a slice at a time between frames, so the window
//! keeps drawing. Everything happens in one transaction, so cancelling
//! leaves the collection as it was.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::glib;
use mylongbox_core::{Database, ValueOutcome, ValuesFile, ValuesReport};

use crate::format;
use crate::i18n::{gettext, gettext_f, ngettext_f};
use crate::import_dialog::{BeforeImport, Part};

/// How long a slice of rows may hold up the window.
const SLICE: Duration = Duration::from_millis(30);
/// The most rows of one kind listed in the report.
const LISTED: usize = 200;

fn grouped(n: usize) -> String {
    format::grouped(&n.to_string())
}

/// What the file would do, in parts with nothing to say left out.
pub fn report_parts(report: &ValuesReport) -> Vec<Part> {
    let part = |title: String, rows: Vec<(String, String)>| {
        let more = rows.len().saturating_sub(LISTED);
        Part {
            title,
            rows: rows.into_iter().take(LISTED).collect(),
            more,
        }
    };
    let listed = |matches: &dyn Fn(&ValueOutcome) -> Option<String>| {
        report
            .rows
            .iter()
            .filter_map(|r| {
                let why = matches(&r.outcome)?;
                let line = gettext_f(
                    "Line {line}: {book}",
                    &[("line", &r.line.to_string()), ("book", &r.label)],
                );
                Some((line, why))
            })
            .collect::<Vec<_>>()
    };
    let counted = |outcome: ValueOutcome| report.count(|o| *o == outcome);
    let mut parts = Vec::new();

    let added = report.added();
    if added > 0 {
        parts.push(part(
            ngettext_f(
                "{count} value to add",
                "{count} values to add",
                added,
                &[("count", &grouped(added))],
            ),
            Vec::new(),
        ));
    }
    let recorded = counted(ValueOutcome::AlreadyRecorded);
    if recorded > 0 {
        parts.push(part(
            ngettext_f(
                "{count} value already recorded, so left out",
                "{count} values already recorded, so left out",
                recorded,
                &[("count", &grouped(recorded))],
            ),
            Vec::new(),
        ));
    }
    let blank = counted(ValueOutcome::NoValue);
    if blank > 0 {
        parts.push(part(
            ngettext_f(
                "{count} row with no value",
                "{count} rows with no value",
                blank,
                &[("count", &grouped(blank))],
            ),
            Vec::new(),
        ));
    }
    let unknown = listed(&|o| {
        (*o == ValueOutcome::UnknownCopy)
            .then(|| gettext("No book in this collection has this Copy ID"))
    });
    if !unknown.is_empty() {
        let n = unknown.len();
        parts.push(part(
            ngettext_f(
                "{count} row for a book not in this collection",
                "{count} rows for books not in this collection",
                n,
                &[("count", &grouped(n))],
            ),
            unknown,
        ));
    }
    let trashed = listed(&|o| {
        (*o == ValueOutcome::InTrash).then(|| gettext("Restore it from Trash to give it a value"))
    });
    if !trashed.is_empty() {
        let n = trashed.len();
        parts.push(part(
            ngettext_f(
                "{count} row for a book in Trash",
                "{count} rows for books in Trash",
                n,
                &[("count", &grouped(n))],
            ),
            trashed,
        ));
    }
    let problems = listed(&|o| match o {
        ValueOutcome::Problem(why) => Some(why.clone()),
        _ => None,
    });
    if !problems.is_empty() {
        let n = problems.len();
        parts.push(part(
            ngettext_f(
                "{count} row that cannot be used",
                "{count} rows that cannot be used",
                n,
                &[("count", &grouped(n))],
            ),
            problems,
        ));
    }
    parts
}

/// Says something went wrong, over `parent`, with a button to close it.
fn alert(parent: &adw::Dialog, heading: &str, body: &str) {
    let alert = adw::AlertDialog::new(Some(heading), Some(body));
    alert.add_response("close", &gettext("_Close"));
    alert.present(Some(parent));
}

/// Where the dialog is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Checking,
    /// The check is done; this many values would be added.
    Checked(usize),
    Adding,
}

struct Update {
    db: Weak<Database>,
    file: ValuesFile,
    file_name: String,
    dialog: adw::Dialog,
    stack: gtk::Stack,
    cancel: gtk::Button,
    add: gtk::Button,
    progress: gtk::ProgressBar,
    progress_label: gtk::Label,
    report: adw::Bin,
    stage: Cell<Stage>,
    cancelled: Cell<bool>,
    /// Keeps a safety copy before the values are added, or says why not.
    before: BeforeImport,
    /// Told how many values were added, once they are kept.
    updated: Box<dyn Fn(usize)>,
}

impl Update {
    /// Shows a stage's page and buttons.
    fn show(&self, stage: Stage) {
        self.stage.set(stage);
        let (page, add) = match stage {
            Stage::Checking | Stage::Adding => ("progress", None),
            Stage::Checked(0) => ("report", Some(gettext("_Add Values"))),
            Stage::Checked(n) => (
                "report",
                Some(ngettext_f(
                    "_Add {count} Value",
                    "_Add {count} Values",
                    n,
                    &[("count", &grouped(n))],
                )),
            ),
        };
        self.stack.set_visible_child_name(page);
        self.add.set_visible(add.is_some());
        if let Some(label) = add {
            self.add.set_label(&label);
        }
        self.add
            .set_sensitive(matches!(stage, Stage::Checked(n) if n > 0));
    }

    fn set_progress(&self, adding: bool, done: usize, total: usize) {
        let (done_text, total_text) = (grouped(done.min(total)), grouped(total));
        let values = [("done", done_text.as_str()), ("total", total_text.as_str())];
        self.progress_label.set_label(&if adding {
            gettext_f("Adding row {done} of {total}\u{2026}", &values)
        } else {
            gettext_f("Checking row {done} of {total}\u{2026}", &values)
        });
        self.progress.set_fraction(if total == 0 {
            1.0
        } else {
            done as f64 / total as f64
        });
    }

    fn show_report(&self, report: &ValuesReport) {
        let page = adw::PreferencesPage::new();
        // A group's title is read as markup, and a file's name is anyone's.
        page.add(
            &adw::PreferencesGroup::builder()
                .title(glib::markup_escape_text(&self.file_name))
                .description(gettext(
                    "Each row adds a value to the history of the book its Copy ID names. Values a book already has are kept.",
                ))
                .build(),
        );
        let parts = report_parts(report);
        if parts.is_empty() {
            let group = adw::PreferencesGroup::new();
            group.add(
                &adw::ActionRow::builder()
                    .title(gettext("The file has no rows"))
                    .build(),
            );
            page.add(&group);
        }
        for part in parts {
            let group = adw::PreferencesGroup::builder().title(&part.title).build();
            if !part.rows.is_empty() {
                let expander = adw::ExpanderRow::builder()
                    .title(gettext("Show Each Row"))
                    .expanded(part.rows.len() <= 5)
                    .build();
                for (title, why) in &part.rows {
                    let row = adw::ActionRow::builder()
                        .use_markup(false)
                        .title(title)
                        .subtitle(why)
                        .subtitle_lines(3)
                        .build();
                    expander.add_row(&row);
                }
                if part.more > 0 {
                    let more = adw::ActionRow::builder()
                        .title(ngettext_f(
                            "And {count} more",
                            "And {count} more",
                            part.more,
                            &[("count", &grouped(part.more))],
                        ))
                        .build();
                    expander.add_row(&more);
                }
                group.add(&expander);
            }
            page.add(&group);
        }
        self.report.set_child(Some(&page));
    }

    fn cancel(&self) {
        match self.stage.get() {
            Stage::Checking | Stage::Adding => self.cancelled.set(true),
            Stage::Checked(_) => {
                self.dialog.force_close();
            }
        }
    }

    /// Says why nothing was added and closes, as nothing is left to do
    /// with a file that failed.
    fn fail(&self, why: &str) {
        alert(&self.dialog, &gettext("No Values Were Added"), why);
        self.show(Stage::Checked(0));
    }
}

/// Reads the rows a slice at a time; a check is undone once every row
/// is read, and otherwise the values are kept.
async fn run(update: Rc<Update>, keep: bool) {
    let (Some(today), Some(db)) = (format::today(), update.db.upgrade()) else {
        update.fail(&gettext("the collection is no longer open"));
        return;
    };
    update.cancelled.set(false);
    update.show(if keep { Stage::Adding } else { Stage::Checking });
    if keep && let Err(why) = (update.before)().await {
        update.fail(&why);
        return;
    }
    let total = update.file.len();
    update.set_progress(keep, 0, total);
    let mut run = match db.start_values() {
        Ok(run) => run,
        Err(e) => {
            update.fail(&e.to_string());
            return;
        }
    };
    loop {
        if update.cancelled.get() {
            let _ = run.abandon();
            update.dialog.force_close();
            return;
        }
        let started = Instant::now();
        let finished = loop {
            match db.add_file_values(&mut run, &update.file, today, 50) {
                Ok(true) => break true,
                Ok(false) if started.elapsed() < SLICE => {}
                Ok(false) => break false,
                Err(e) => {
                    let _ = run.abandon();
                    update.fail(&e.to_string());
                    return;
                }
            }
        };
        update.set_progress(keep, run.rows_done(), total);
        if finished {
            break;
        }
        // Below the priority of drawing, so each slice gets shown.
        glib::timeout_future_with_priority(glib::Priority::DEFAULT_IDLE, Duration::ZERO).await;
    }
    if keep {
        match run.finish() {
            Ok(report) => {
                (update.updated)(report.added());
                update.dialog.force_close();
            }
            Err(e) => update.fail(&e.to_string()),
        }
    } else {
        match run.abandon() {
            Ok(report) => {
                update.show_report(&report);
                update.show(Stage::Checked(report.added()));
            }
            Err(e) => update.fail(&e.to_string()),
        }
    }
}

/// Opens the dialog for a file read into `file` and checks its rows.
/// `before` runs as the values start to be added, which stops if it
/// fails; `updated` is told how many values were added once they are
/// kept.
pub fn open(
    parent: &impl IsA<gtk::Widget>,
    file_name: &str,
    file: ValuesFile,
    db: &Rc<Database>,
    before: BeforeImport,
    updated: impl Fn(usize) + 'static,
) {
    let progress = gtk::ProgressBar::builder().width_request(320).build();
    let progress_label = gtk::Label::new(None);
    let progress_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .valign(gtk::Align::Center)
        .halign(gtk::Align::Center)
        .build();
    progress_box.append(&progress_label);
    progress_box.append(&progress);
    progress_box.append(
        &gtk::Label::builder()
            .label(gettext(
                "Nothing is saved until the end, so cancelling leaves the collection as it was.",
            ))
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label"])
            .build(),
    );

    let report = adw::Bin::new();

    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    stack.add_named(&progress_box, Some("progress"));
    stack.add_named(&report, Some("report"));

    let cancel = gtk::Button::with_mnemonic(&gettext("_Cancel"));
    let add = gtk::Button::builder()
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&add);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    let dialog = adw::Dialog::builder()
        .title(gettext("Update Values from a File"))
        .content_width(640)
        .content_height(720)
        .child(&toolbar)
        .can_close(false)
        .build();

    let update = Rc::new(Update {
        db: Rc::downgrade(db),
        file,
        file_name: file_name.to_owned(),
        dialog: dialog.clone(),
        stack,
        cancel: cancel.clone(),
        add: add.clone(),
        progress,
        progress_label,
        report,
        stage: Cell::new(Stage::Checking),
        cancelled: Cell::new(false),
        before,
        updated: Box::new(updated),
    });
    {
        let weak = Rc::downgrade(&update);
        dialog.connect_close_attempt(move |_| {
            if let Some(u) = weak.upgrade() {
                u.cancel();
            }
        });
    }
    {
        let weak = Rc::downgrade(&update);
        update.cancel.connect_clicked(move |_| {
            if let Some(u) = weak.upgrade() {
                u.cancel();
            }
        });
    }
    {
        let weak = Rc::downgrade(&update);
        add.connect_clicked(move |_| {
            if let Some(u) = weak.upgrade()
                && matches!(u.stage.get(), Stage::Checked(n) if n > 0)
            {
                glib::spawn_future_local(run(u, true));
            }
        });
    }
    glib::spawn_future_local(run(update.clone(), false));
    // The dialog's state lives as long as the dialog.
    let keep = RefCell::new(Some(update));
    dialog.connect_closed(move |_| {
        keep.borrow_mut().take();
    });
    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;
    use mylongbox_core::ValueRowReport;

    fn row(line: usize, label: &str, outcome: ValueOutcome) -> ValueRowReport {
        ValueRowReport {
            line,
            label: label.to_owned(),
            outcome,
        }
    }

    #[test]
    fn the_report_counts_each_kind_and_lists_what_needs_a_look() {
        let report = ValuesReport {
            rows: vec![
                row(2, "Thor (1966 series) #337", ValueOutcome::Added),
                row(3, "Thor (1966 series) #338", ValueOutcome::Added),
                row(4, "Thor (1966 series) #339", ValueOutcome::AlreadyRecorded),
                row(5, "Thor (1966 series) #340", ValueOutcome::NoValue),
                row(6, "abc", ValueOutcome::UnknownCopy),
                row(7, "Thor (1966 series) #341", ValueOutcome::InTrash),
                row(
                    8,
                    "Thor (1966 series) #342",
                    ValueOutcome::Problem("the value cannot be read".into()),
                ),
            ],
        };
        let parts = report_parts(&report);
        let titles: Vec<&str> = parts.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "2 values to add",
                "1 value already recorded, so left out",
                "1 row with no value",
                "1 row for a book not in this collection",
                "1 row for a book in Trash",
                "1 row that cannot be used",
            ]
        );
        assert!(parts[..3].iter().all(|p| p.rows.is_empty()));
        assert_eq!(parts[3].rows[0].0, "Line 6: abc");
        assert_eq!(
            parts[5].rows[0],
            (
                "Line 8: Thor (1966 series) #342".to_owned(),
                "the value cannot be read".to_owned()
            )
        );
    }

    #[test]
    fn a_long_list_is_cut_short_and_counted() {
        let report = ValuesReport {
            rows: (0..LISTED + 7)
                .map(|i| row(i + 2, "x", ValueOutcome::UnknownCopy))
                .collect(),
        };
        let parts = report_parts(&report);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].rows.len(), LISTED);
        assert_eq!(parts[0].more, 7);
    }

    #[test]
    fn a_file_with_nothing_to_say_has_no_parts() {
        assert!(report_parts(&ValuesReport::default()).is_empty());
    }
}
