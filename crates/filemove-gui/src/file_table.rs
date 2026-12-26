//! The files of one job, shown as a table below its row.
//!
//! A job that has not started shows the files that it would transfer, and each of them can be removed.
//! The sources are walked on a background thread.
//! A job that started shows its files with their states, of which only the visible ones are read.

use std::ops::Range;
use std::path::Path;

use cli_tools_common::format_size;
use cli_tools_filemove::{FileOutcome, JobCommand, JobFile, JobFileState, JobId, JobQueue, PlannedFile};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, WeakEntity, Window, div,
    px,
};

use crate::app::AppView;
use crate::control_ids::{ONLY_PROBLEMS, REMOVE_FILE, file_cell, of_job};
use crate::theme::{color, palette};

/// Height of the table.
const TABLE_HEIGHT: Pixels = px(260.0);

/// Rows that are read before the visible ones are known.
const FIRST_ROWS: usize = 50;

/// The columns with their widths.
const COLUMNS: [(FileColumn, f32); 5] = [
    (FileColumn::Name, 300.0),
    (FileColumn::Size, 90.0),
    (FileColumn::State, 200.0),
    (FileColumn::Target, 360.0),
    (FileColumn::Remove, 40.0),
];

/// The open file list of a job.
pub struct FileTable {
    /// The job.
    pub job: JobId,
    /// The table with the files.
    state: Entity<TableState<FileDelegate>>,
}

/// Gives the table its rows.
pub struct FileDelegate {
    /// The queue with the job.
    queue: JobQueue,
    /// The job.
    job: JobId,
    /// Runs the commands.
    view: WeakEntity<AppView>,
    /// What is shown.
    rows: FileRows,
    /// Whether only files that failed or were skipped are shown.
    only_problems: bool,
    /// The revision of the file list that is shown.
    revision: Option<u64>,
    /// The rows on the screen.
    visible: Range<usize>,
}

/// The files that the table shows.
enum FileRows {
    /// The sources are being walked.
    Planning,
    /// The files of a job that has not started.
    Planned(Vec<PlannedFile>),
    /// The files of a job that started.
    Started {
        /// Number of files in the list.
        count: usize,
        /// Place of the first file that was read.
        first: usize,
        /// The files that were read.
        files: Vec<JobFile>,
    },
}

/// A column of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileColumn {
    Name,
    Size,
    State,
    Target,
    Remove,
}

impl FileTable {
    /// Open the list of a job.
    pub fn new(job: JobId, queue: JobQueue, window: &mut Window, cx: &mut Context<AppView>) -> Self {
        let delegate = FileDelegate {
            queue,
            job,
            view: cx.weak_entity(),
            rows: FileRows::Planning,
            only_problems: false,
            revision: None,
            visible: 0..FIRST_ROWS,
        };
        let state = cx.new(|cx| {
            TableState::new(delegate, window, cx)
                .sortable(false)
                .col_movable(false)
                .col_selectable(false)
        });
        Self { job, state }
    }

    /// Walk the sources of a job that has not started.
    pub fn plan(&self, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            let (queue, job) = (table.delegate().queue.clone(), self.job);
            let planned = cx.background_spawn(async move { queue.planned_files(job) });
            cx.spawn(async move |table, cx| {
                let files = planned.await.unwrap_or_default();
                // The table may be closed, and the job may have started meanwhile.
                let _ = table.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    if matches!(delegate.rows, FileRows::Planning) {
                        delegate.rows = FileRows::Planned(files);
                        table.refresh(cx);
                    }
                });
            })
            .detach();
        });
    }

    /// Follow the files of a job that started.
    pub fn follow(&self, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            if table.delegate_mut().read_changes() {
                cx.notify();
            }
        });
    }

    /// The table, with the filter for a job that started.
    pub fn render(&self, cx: &App) -> Div {
        let delegate = self.state.read(cx).delegate();
        let is_started = matches!(delegate.rows, FileRows::Started { .. });
        let state = self.state.clone();
        div()
            .relative()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .pb_3()
            .when(is_started, |table| {
                table.child(
                    Checkbox::new(of_job(ONLY_PROBLEMS, self.job))
                        .label("Only failed and skipped files")
                        .checked(delegate.only_problems)
                        .xsmall()
                        .on_change(move |is_on, _, cx| {
                            state.update(cx, |table, cx| {
                                let delegate = table.delegate_mut();
                                delegate.only_problems = *is_on;
                                delegate.revision = None;
                                delegate.read_changes();
                                table.refresh(cx);
                            });
                        }),
                )
            })
            .child(
                div().h(TABLE_HEIGHT).child(
                    DataTable::new(&self.state)
                        .accessibility_label(format!("Files of job {}", self.job))
                        .xsmall(),
                ),
            )
    }
}

impl FileDelegate {
    /// Read the visible files again when the list changed, and return whether it did.
    fn read_changes(&mut self) -> bool {
        let Ok(revision) = self.queue.files_revision(self.job) else {
            return false;
        };
        if self.revision == Some(revision) && matches!(self.rows, FileRows::Started { .. }) {
            return false;
        }
        self.revision = Some(revision);
        self.read_visible();
        true
    }

    /// Read the files of the visible rows.
    fn read_visible(&mut self) {
        // The job can only be missing when it was just removed, and then the table goes away with it.
        self.rows = if self.only_problems {
            let files = self.queue.problem_files(self.job).unwrap_or_default();
            FileRows::Started {
                count: files.len(),
                first: 0,
                files,
            }
        } else {
            FileRows::Started {
                count: self.queue.file_count(self.job).unwrap_or_default(),
                first: self.visible.start,
                files: self.queue.files(self.job, self.visible.clone()).unwrap_or_default(),
            }
        };
    }

    /// The text of a cell.
    fn text(&self, row: usize, column: FileColumn) -> String {
        match &self.rows {
            FileRows::Planning => String::new(),
            FileRows::Planned(files) => files.get(row).map_or_else(String::new, |file| match column {
                FileColumn::Name => file_name(&file.source),
                FileColumn::Size => format_size(file.size),
                FileColumn::Target => file.target.display().to_string(),
                FileColumn::State | FileColumn::Remove => String::new(),
            }),
            FileRows::Started { .. } => self.started_file(row).map_or_else(String::new, |file| match column {
                FileColumn::Name => file_name(&file.source),
                FileColumn::Size => format_size(file.size),
                FileColumn::State => describe_state(&file.state),
                FileColumn::Target => file.target.display().to_string(),
                FileColumn::Remove => String::new(),
            }),
        }
    }

    /// The file of a row, if it was read.
    fn started_file(&self, row: usize) -> Option<&JobFile> {
        match &self.rows {
            FileRows::Started { first, files, .. } => files.get(row.checked_sub(*first)?),
            FileRows::Planning | FileRows::Planned(_) => None,
        }
    }

    /// Whether the file of a row has a problem.
    fn is_problem(&self, row: usize) -> bool {
        self.started_file(row).is_some_and(|file| {
            matches!(
                file.state,
                JobFileState::Retrying(_) | JobFileState::Done(FileOutcome::Failed(_) | FileOutcome::Skipped(_))
            )
        })
    }

    /// Leave the file of a row out of the job.
    fn remove(&mut self, row: usize, cx: &mut Context<TableState<Self>>) {
        let FileRows::Planned(files) = &mut self.rows else {
            return;
        };
        if row >= files.len() {
            return;
        }
        let file = files.remove(row);
        let job = self.job;
        // The view reads this table when it updates, so it runs the command afterwards.
        let view = self.view.clone();
        cx.defer(move |cx| {
            let _ = view.update(cx, |view, cx| {
                view.run_command(job, JobCommand::Exclude(file.source), cx);
            });
        });
        cx.notify();
    }
}

impl TableDelegate for FileDelegate {
    fn columns_count(&self, _: &App) -> usize {
        COLUMNS.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        match &self.rows {
            FileRows::Planning => 0,
            FileRows::Planned(files) => files.len(),
            FileRows::Started { count, .. } => *count,
        }
    }

    fn column(&self, index: usize, _: &App) -> Column {
        let Some((column, width)) = COLUMNS.get(index) else {
            return Column::new("", "");
        };
        let name = match column {
            FileColumn::Name => "File",
            FileColumn::Size => "Size",
            FileColumn::State => "State",
            FileColumn::Target => "Target",
            FileColumn::Remove => "",
        };
        let table_column = Column::new(name, name).width(px(*width));
        if *column == FileColumn::Size {
            table_column.text_right()
        } else {
            table_column
        }
    }

    fn visible_rows_changed(&mut self, visible: Range<usize>, _: &mut Window, _: &mut Context<TableState<Self>>) {
        self.visible = visible;
        if matches!(self.rows, FileRows::Started { .. }) && !self.only_problems {
            self.read_visible();
        }
    }

    fn render_td(
        &mut self,
        row: usize,
        index: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some((column, _)) = COLUMNS.get(index) else {
            return div().into_any_element();
        };
        if *column == FileColumn::Remove {
            return self.render_remove(row, cx);
        }
        let text = SharedString::from(self.text(row, *column));
        div()
            .id(file_cell(row, index))
            .aria_label(text.clone())
            .test_support()
            .truncate()
            .when(*column == FileColumn::State && self.is_problem(row), |cell| {
                cell.text_color(color(palette(cx).warning))
            })
            .child(text)
            .into_any_element()
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(match self.rows {
                FileRows::Planning => "Reading the files",
                FileRows::Planned(_) | FileRows::Started { .. } => "No files",
            })
    }

    fn cell_label(&self, row: usize, index: usize, _: &App) -> Option<SharedString> {
        let (column, _) = COLUMNS.get(index)?;
        Some(self.text(row, *column).into())
    }
}

impl FileDelegate {
    /// The button that leaves a file out of a job that has not started.
    fn render_remove(&self, row: usize, cx: &Context<TableState<Self>>) -> AnyElement {
        if !matches!(self.rows, FileRows::Planned(_)) {
            return div().into_any_element();
        }
        Button::new((REMOVE_FILE, row))
            .icon(IconName::Close)
            .tooltip("Remove from the job")
            .accessibility_label("Remove from the job")
            .ghost()
            .xsmall()
            .on_click(cx.listener(move |table, _, _, cx| table.delegate_mut().remove(row, cx)))
            .into_any_element()
    }
}

/// The name of a file without its directory.
fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The state of a file in a few words.
fn describe_state(state: &JobFileState) -> String {
    match state {
        JobFileState::Copying => "Copying".to_string(),
        JobFileState::Verifying => "Verifying".to_string(),
        JobFileState::Retrying(reason) => format!("Trying again: {reason}"),
        JobFileState::Stopped => "Stopped".to_string(),
        JobFileState::Done(FileOutcome::Copied { verified: true }) => "Copied and verified".to_string(),
        JobFileState::Done(FileOutcome::Copied { verified: false }) => "Copied".to_string(),
        JobFileState::Done(FileOutcome::Renamed) => "Moved".to_string(),
        JobFileState::Done(FileOutcome::Skipped(reason)) => format!("Skipped: {reason}"),
        JobFileState::Done(FileOutcome::Failed(reason)) => format!("Failed: {reason}"),
    }
}
