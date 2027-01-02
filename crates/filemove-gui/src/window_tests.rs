//! Tests that drive the real window over a real queue.

#![expect(
    clippy::future_not_send,
    reason = "the test contexts of GPUI stay on their foreground thread"
)]

use std::num::NonZeroUsize;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use cli_tools_common::load_user_config_section_at;
use cli_tools_filemove::config::{CONFIG_SECTION, CloseButton, FilemoveConfig};
use cli_tools_filemove::{
    ConflictPolicy, DriveType, FileOutcome, JobCommand, JobFileState, JobId, JobState, Operation, TransferJob,
    TransferOptions, VerifyMode, WaitReason, WindowRequest,
};
#[cfg(windows)]
use cli_tools_filemove::{config::BypassKey, explorer::ExplorerScope, test_support::TemporaryExplorer};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, ElementId, ExternalPaths, FileDropEvent, TestAppContext, VisualTestContext, Window, point, px,
    size,
};

use crate::closing::QUIT_KEYS;
use crate::control_ids::{
    ANSWER_OVERWRITE, ANSWER_SKIP, APPLY_TO_ALL, CONFLICT, COPY_PROBLEMS, COPY_SELECTION, DISMISS_ERROR, DRIVE_TYPE,
    EMPTY_HINT, ERROR_LINE, FILES, HANDLE, JOB_ROW, MAIN_MENU, MAX_JOBS, MENU, MOVE_SELECTION, NEVER_ASK,
    ONLY_PROBLEMS, PAUSE, QUIT_NOW, REMOVE, REMOVE_FILE, RESUME, RETRY, SETTINGS, STOP, UNATTENDED, VERIFICATION,
    VERIFY, WHOLE_TEXT, file_cell, limit_control, of_job,
};
#[cfg(windows)]
use crate::control_ids::{BYPASS_KEY, EXPLORER};
use crate::test_helpers::{CONFIG_FILE, Fixture};

/// Longer than the pointer has to rest before a tooltip shows.
const TOOLTIP_DELAY: Duration = Duration::from_secs(1);

/// The button of a question that says yes, whose id gpui-kit chooses.
const CONFIRM: &str = "ok";

/// Close the open question without saying yes.
fn dismiss_question(fixture: &Fixture, cx: &mut TestAppContext) {
    fixture.drive(cx, |window, cx| {
        assert!(window.has_active_dialog(cx));
        window.press("escape", cx);
    });
    fixture.drive(cx, |window, cx| assert!(!window.has_active_dialog(cx)));
}

#[gpui_kit::test]
async fn a_submitted_job_shows_its_row_and_its_progress(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let id = fixture.copy(&["one.txt", "two.txt"]);
    let row = of_job(JOB_ROW, id);
    fixture
        .wait_for(cx, |window, _| {
            window
                .try_find(row.clone())
                .and_then(|row| {
                    row.label()
                        .map(|label| label.contains("Finished") && label.contains("100%"))
                })
                .unwrap_or_default()
        })
        .await;
    let label = fixture.drive(cx, |window, _| window.find(row).label().unwrap().to_string());
    assert!(label.starts_with("Job 1, Finished. "), "{label}");
    assert!(label.contains("one.txt and 1 more to "), "{label}");
    assert!(label.ends_with("100%. 14 B of 14 B. 2 verified  2 files"), "{label}");
    assert!(fixture.tree.exists("to/one.txt"));
}

#[gpui_kit::test]
async fn a_running_job_is_paused_continued_stopped_and_removed(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt", "two.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;

    fixture.drive(cx, |window, cx| window.click(of_job(PAUSE, id), cx));
    assert_eq!(fixture.job(id).state, JobState::Paused);
    fixture.drive(cx, |window, cx| {
        assert!(window.try_find(of_job(PAUSE, id)).is_none());
        window.click(of_job(RESUME, id), cx);
    });
    assert_eq!(fixture.job(id).state, JobState::Running);

    fixture.drive(cx, |window, cx| window.click(of_job(STOP, id), cx));
    gate.open();
    fixture.wait_for_state(cx, id, JobState::Cancelled).await;
    assert!(!fixture.tree.exists("to/one.txt"));

    // The job can continue, so each way to remove it asks.
    fixture.drive(cx, |window, cx| window.click(of_job(REMOVE, id), cx));
    dismiss_question(&fixture, cx);
    fixture.choose(cx, of_job(MENU, id), "Remove from the list");
    dismiss_question(&fixture, cx);
    fixture.drive(cx, |window, cx| {
        window.click(of_job(JOB_ROW, id), cx);
        window.press("delete", cx);
    });
    dismiss_question(&fixture, cx);
    assert_eq!(fixture.job(id).state, JobState::Cancelled);

    fixture.drive(cx, |window, cx| window.click(of_job(REMOVE, id), cx));
    fixture.drive(cx, |window, cx| window.click(CONFIRM, cx));
    assert_eq!(fixture.queue.jobs(), []);
    fixture.drive(cx, |window, _| assert!(window.try_find(of_job(JOB_ROW, id)).is_none()));
}

#[gpui_kit::test]
async fn the_options_of_a_running_job_can_be_changed(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;
    let shown = |cx: &mut TestAppContext, control| {
        fixture.drive(cx, |window, _| {
            window.find(of_job(control, id)).label().map(ToString::to_string)
        })
    };
    assert_eq!(shown(cx, VERIFY).as_deref(), Some("Compare the contents"));
    assert_eq!(shown(cx, CONFLICT).as_deref(), Some("Ask"));
    fixture.choose(cx, of_job(VERIFY, id), "Compare the size");
    fixture.choose(cx, of_job(CONFLICT, id), "Keep both");
    fixture.drive(cx, |window, cx| window.click(of_job(UNATTENDED, id), cx));
    let options = fixture.job(id).options;
    assert_eq!(
        (options.verify, options.conflict, options.unattended),
        (VerifyMode::Size, ConflictPolicy::Rename, true)
    );
    assert_eq!(shown(cx, VERIFY).as_deref(), Some("Compare the size"));
    assert_eq!(shown(cx, CONFLICT).as_deref(), Some("Keep both"));

    // The choice follows a change from somewhere else.
    let changed = TransferOptions {
        verify: VerifyMode::None,
        ..options
    };
    fixture.queue.command(id, JobCommand::SetOptions(changed)).unwrap();
    fixture
        .wait_for(cx, |window, _| {
            window.find(of_job(VERIFY, id)).label() == Some("Do not verify")
        })
        .await;
    gate.open();
    fixture.wait_for_state(cx, id, JobState::Finished).await;
}

/// Start a job, and queue three more behind it.
async fn queue_of_four(fixture: &Fixture, cx: &mut TestAppContext) -> [JobId; 4] {
    let first = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, first, JobState::Running).await;
    let jobs = [
        first,
        fixture.copy(&["two.txt"]),
        fixture.copy(&["three.txt"]),
        fixture.copy(&["four.txt"]),
    ];
    let queue = fixture.queue.clone();
    let is_settled = move || {
        queue
            .jobs()
            .iter()
            .skip(1)
            .all(|job| job.wait.is_some_and(|wait| wait != WaitReason::Drives))
    };
    fixture.wait_for(cx, move |_, _| is_settled()).await;
    fixture.wait_for_state(cx, jobs[3], JobState::Waiting).await;
    jobs
}

/// The numbers of the jobs from the first to the last.
fn order(fixture: &Fixture) -> Vec<u64> {
    fixture.queue.jobs().iter().map(|job| job.id.0).collect()
}

#[gpui_kit::test]
async fn an_error_stays_until_it_is_dismissed(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;
    let error = "The job cannot be changed. ".repeat(20);
    fixture.view.update(cx, |view, cx| {
        view.show_result(Err(anyhow::anyhow!(error.clone())), cx);
    });
    // A command that succeeds does not hide it.
    fixture.drive(cx, |window, cx| window.click(of_job(PAUSE, id), cx));
    assert_eq!(fixture.job(id).state, JobState::Paused);
    fixture.drive(cx, |window, cx| {
        let line = window.find(ERROR_LINE);
        assert_eq!(line.label(), Some(error.as_str()));
        // The text is on one line, and the buttons beside it stay in the window.
        assert!(line.bounds().size.height < px(30.0), "{:?}", line.bounds());
        assert!(window.find(SETTINGS).visible());
        window.hover(ERROR_LINE, cx);
    });
    assert_eq!(tooltip(&fixture, cx), Some(error));

    fixture.drive(cx, |window, cx| window.click(DISMISS_ERROR, cx));
    fixture.drive(cx, |window, _| assert!(window.try_find(ERROR_LINE).is_none()));
    gate.open();
}

#[gpui_kit::test]
async fn waiting_jobs_are_dragged_into_another_order(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_one_job_at_a_time(cx);
    let [first, second, third, fourth] = queue_of_four(&fixture, cx).await;
    let drag = |cx: &mut TestAppContext, from, onto| {
        fixture.drive(cx, |window, cx| {
            window.drag_to(of_job(HANDLE, from), of_job(JOB_ROW, onto), cx);
        });
    };
    drag(cx, fourth, second);
    assert_eq!(order(&fixture), [1, 4, 2, 3]);
    drag(cx, fourth, third);
    assert_eq!(order(&fixture), [1, 2, 3, 4]);
    // The running job keeps its place, and nothing goes before it.
    drag(cx, first, third);
    drag(cx, second, first);
    assert_eq!(order(&fixture), [1, 2, 3, 4]);

    drag(cx, third, second);
    gate.open();
    for id in [first, second, third, fourth] {
        fixture.wait_for_state(cx, id, JobState::Finished).await;
    }
}

#[gpui_kit::test]
async fn waiting_jobs_are_moved_and_started_with_the_keyboard(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_one_job_at_a_time(cx);
    let [_, second, _, fourth] = queue_of_four(&fixture, cx).await;
    let press = |cx: &mut TestAppContext, id, key: &str| {
        fixture.drive(cx, |window, cx| {
            window.click(of_job(JOB_ROW, id), cx);
            window.press(key, cx);
        });
    };
    press(cx, second, "alt-down");
    assert_eq!(order(&fixture), [1, 3, 2, 4]);
    press(cx, fourth, "alt-home");
    assert_eq!(order(&fixture), [1, 4, 3, 2]);
    press(cx, second, "alt-up");
    assert_eq!(order(&fixture), [1, 4, 2, 3]);
    press(cx, second, "alt-enter");
    fixture.wait_for_state(cx, second, JobState::Running).await;
    gate.open();
    fixture.wait_for_state(cx, fourth, JobState::Finished).await;
}

/// The states of the jobs from the first to the last.
fn states(fixture: &Fixture) -> Vec<JobState> {
    fixture.queue.jobs().iter().map(|job| job.state).collect()
}

#[gpui_kit::test]
async fn all_jobs_are_paused_and_continued(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_one_job_at_a_time(cx);
    let [first, second, third, fourth] = queue_of_four(&fixture, cx).await;
    fixture.drive(cx, |window, cx| window.click(of_job(STOP, third), cx));
    fixture.wait_for_state(cx, third, JobState::Cancelled).await;

    fixture.choose(cx, MAIN_MENU, "Pause all");
    assert_eq!(
        states(&fixture),
        [
            JobState::Paused,
            JobState::Paused,
            JobState::Cancelled,
            JobState::Paused
        ]
    );
    // No waiting job took the place of the paused one.
    assert_eq!(fixture.queue.file_count(fourth).unwrap(), 0);

    fixture.choose(cx, MAIN_MENU, "Continue all");
    assert!(
        states(&fixture)
            .iter()
            .all(|state| matches!(state, JobState::Running | JobState::Waiting))
    );
    // Only the job that ran before goes on at once, since no other one was started by the pause.
    assert_eq!(fixture.job(first).state, JobState::Running);
    assert_eq!(fixture.job(second).state, JobState::Waiting);
    gate.open();
    for id in [first, third, fourth] {
        fixture.wait_for_state(cx, id, JobState::Finished).await;
    }
}

#[gpui_kit::test]
async fn only_finished_jobs_are_removed_together(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_one_job_at_a_time(cx);
    let [first, second, third, fourth] = queue_of_four(&fixture, cx).await;
    for (id, state) in [(second, JobState::Cancelled), (fourth, JobState::Paused)] {
        let control = if state == JobState::Paused { PAUSE } else { STOP };
        fixture.drive(cx, |window, cx| window.click(of_job(control, id), cx));
        fixture.wait_for_state(cx, id, state).await;
    }
    gate.open();
    for id in [first, third] {
        fixture.wait_for_state(cx, id, JobState::Finished).await;
    }
    fixture.choose(cx, MAIN_MENU, "Remove finished");
    assert_eq!(order(&fixture), [second.0, fourth.0]);
    assert_eq!(states(&fixture), [JobState::Cancelled, JobState::Paused]);
}

#[gpui_kit::test]
async fn a_job_is_paused_continued_and_removed_with_the_keyboard(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;
    fixture.drive(cx, |window, cx| {
        window.click(of_job(JOB_ROW, id), cx);
        // A job that has not ended stays, and other shortcuts are left alone.
        window.press("delete", cx);
        window.press("shift-space", cx);
    });
    assert_eq!(fixture.job(id).state, JobState::Running);
    fixture.drive(cx, |window, cx| window.press("space", cx));
    assert_eq!(fixture.job(id).state, JobState::Paused);
    fixture.drive(cx, |window, cx| window.press("space", cx));
    assert_eq!(fixture.job(id).state, JobState::Running);

    // Space belongs to the focused button, which opens and closes the file list.
    fixture.drive(cx, |window, cx| {
        window.press("tab", cx);
        window.press("space", cx);
    });
    assert!(fixture.view.read_with(cx, |view, _| view.file_table.is_some()));
    fixture.drive(cx, |window, cx| window.press("space", cx));
    assert!(fixture.view.read_with(cx, |view, _| view.file_table.is_none()));
    assert_eq!(fixture.job(id).state, JobState::Running);

    gate.open();
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    fixture.drive(cx, |window, cx| {
        window.click(of_job(JOB_ROW, id), cx);
        // A finished job has nothing to continue, and only the keys for it remove a job.
        window.press("space", cx);
        window.press("a", cx);
    });
    assert_eq!(fixture.job(id).state, JobState::Finished);
    // No key sent a command that the queue refused.
    assert_eq!(fixture.view.read_with(cx, |view, _| view.error.clone()), None);
    fixture.drive(cx, |window, cx| window.press("delete", cx));
    assert_eq!(fixture.queue.jobs(), []);
}

#[gpui_kit::test]
async fn the_choice_for_all_files_lasts_as_long_as_the_question(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.tree.file_with("to/one.txt", "existing");
    let id = fixture.copy(&["one.txt"]);
    fixture
        .wait_for(cx, move |window, _| window.try_find(of_job(APPLY_TO_ALL, id)).is_some())
        .await;
    fixture.drive(cx, |window, cx| window.click(of_job(APPLY_TO_ALL, id), cx));

    // A change of another job keeps it.
    fixture.copy(&["two.txt"]);
    let view = fixture.view.clone();
    fixture.wait_for(cx, move |_, cx| view.read(cx).rows.len() == 2).await;
    fixture.drive(cx, |window, _| {
        assert_eq!(window.find(of_job(APPLY_TO_ALL, id)).checked(), Some(true));
    });

    // A job that is stopped takes its question away without an answer.
    fixture.drive(cx, |window, cx| window.click(of_job(STOP, id), cx));
    fixture.wait_for_state(cx, id, JobState::Cancelled).await;
    assert!(fixture.view.read_with(cx, |view, _| view.apply_to_all.is_empty()));
}

#[gpui_kit::test]
async fn an_answer_for_all_files_is_asked_for_once(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    for name in ["one.txt", "two.txt", "three.txt"] {
        fixture.tree.file_with(&format!("to/{name}"), "existing");
    }
    let id = fixture.copy(&["one.txt", "two.txt", "three.txt"]);
    fixture
        .wait_for(cx, move |window, _| {
            window.try_find(of_job(ANSWER_OVERWRITE, id)).is_some()
        })
        .await;
    fixture.drive(cx, |window, cx| {
        window.click(of_job(APPLY_TO_ALL, id), cx);
        window.click(of_job(ANSWER_OVERWRITE, id), cx);
    });
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    assert_eq!(fixture.tree.read("to/three.txt"), "three.txt");
    fixture.drive(cx, |window, _| {
        assert!(window.try_find(of_job(ANSWER_SKIP, id)).is_none());
    });
}

#[gpui_kit::test]
async fn an_answer_for_all_files_counts_for_its_own_job(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    for name in ["one.txt", "two.txt", "three.txt", "four.txt"] {
        fixture.tree.file_with(&format!("to/{name}"), "existing");
    }
    let first = fixture.copy(&["one.txt", "two.txt"]);
    let second = fixture.copy(&["three.txt", "four.txt"]);
    // The drive may allow only one job at a time.
    fixture.queue.command(second, JobCommand::Start).unwrap();
    fixture
        .wait_for(cx, move |window, _| {
            [first, second]
                .iter()
                .all(|id| window.try_find(of_job(ANSWER_OVERWRITE, *id)).is_some())
        })
        .await;
    fixture.drive(cx, |window, cx| {
        window.click(of_job(APPLY_TO_ALL, first), cx);
        assert_eq!(window.find(of_job(APPLY_TO_ALL, first)).checked(), Some(true));
        assert_eq!(window.find(of_job(APPLY_TO_ALL, second)).checked(), Some(false));
        window.click(of_job(ANSWER_OVERWRITE, first), cx);
    });
    fixture.wait_for_state(cx, first, JobState::Finished).await;

    let answered = fixture.job(second).conflict.unwrap().source.path;
    fixture.drive(cx, |window, cx| {
        assert_eq!(window.find(of_job(APPLY_TO_ALL, second)).checked(), Some(false));
        window.click(of_job(ANSWER_OVERWRITE, second), cx);
    });
    // The other file of the job gets a question of its own.
    let view = fixture.view.clone();
    fixture
        .wait_for(cx, move |_, cx| {
            let rows = &view.read(cx).rows;
            let conflict = rows.iter().find_map(|row| row.status.conflict.as_ref());
            conflict.is_some_and(|conflict| conflict.source.path != answered)
        })
        .await;
    fixture.drive(cx, |window, cx| window.click(of_job(ANSWER_SKIP, second), cx));
    fixture.wait_for_state(cx, second, JobState::Finished).await;
    assert_eq!(fixture.job(second).progress.files_skipped, 1);
}

#[gpui_kit::test]
async fn failed_files_are_tried_again_as_a_new_job(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    // A directory in the place of the file fails the copy.
    fixture.tree.dir("to/one.txt");
    let id = fixture.copy(&["one.txt", "two.txt"]);
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    assert_eq!(fixture.job(id).progress.files_failed, 1);
    std::fs::remove_dir(fixture.tree.join("to/one.txt")).unwrap();
    fixture.drive(cx, |window, cx| window.click(of_job(RETRY, id), cx));
    let retry = fixture.queue.jobs()[1].id;
    fixture.wait_for_state(cx, retry, JobState::Finished).await;
    assert_eq!(fixture.tree.read("to/one.txt"), "one.txt");
}

/// The text of a cell of the open file list.
fn cell(window: &Window, row: usize, column: usize) -> Option<String> {
    let cell = window.try_find(file_cell(row, column))?;
    cell.label().map(ToString::to_string)
}

/// The text of the tooltip that shows when the pointer rests.
fn tooltip(fixture: &Fixture, cx: &mut TestAppContext) -> Option<String> {
    cx.executor().advance_clock(TOOLTIP_DELAY);
    cx.run_until_parked();
    fixture.drive(cx, |window, cx| {
        window.render_frame(cx);
        window.try_find(WHOLE_TEXT)?.label().map(ToString::to_string)
    })
}

#[gpui_kit::test]
async fn a_file_is_removed_from_a_waiting_job(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_one_job_at_a_time(cx);
    let first = fixture.copy(&["zero.txt"]);
    fixture.wait_for_state(cx, first, JobState::Running).await;
    let id = fixture.copy(&["one.txt", "two.txt"]);
    fixture.wait_for_state(cx, id, JobState::Waiting).await;
    fixture.drive(cx, |window, cx| window.click(of_job(FILES, id), cx));
    fixture
        .wait_for(cx, |window, _| cell(window, 1, 0).as_deref() == Some("two.txt"))
        .await;
    fixture.drive(cx, |window, cx| window.click((REMOVE_FILE, 0_usize), cx));
    fixture.drive(cx, |window, _| {
        assert_eq!(cell(window, 0, 0).as_deref(), Some("two.txt"));
        assert_eq!(cell(window, 1, 0), None);
    });
    gate.open();
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    assert!(!fixture.tree.exists("to/one.txt"));
    assert!(fixture.tree.exists("to/two.txt"));
    fixture.drive(cx, |window, _| {
        assert_eq!(cell(window, 0, 2).as_deref(), Some("Copied and verified"));
    });
}

#[gpui_kit::test]
async fn the_file_list_can_show_only_the_problems(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.tree.dir("to/two.txt");
    let id = fixture.copy(&["one.txt", "two.txt"]);
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    fixture.drive(cx, |window, cx| window.click(of_job(FILES, id), cx));
    fixture.drive(cx, |window, cx| {
        assert!(cell(window, 1, 0).is_some());
        window.click(of_job(ONLY_PROBLEMS, id), cx);
    });
    fixture.drive(cx, |window, cx| {
        assert_eq!(cell(window, 0, 0).as_deref(), Some("two.txt"));
        assert!(cell(window, 0, 2).unwrap().starts_with("Failed: "));
        assert_eq!(cell(window, 1, 0), None);
        window.click(of_job(FILES, id), cx);
    });
    fixture.drive(cx, |window, _| assert_eq!(cell(window, 0, 0), None));
}

#[gpui_kit::test]
async fn files_with_the_same_name_are_told_apart(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    for directory in ["monday", "tuesday"] {
        fixture
            .tree
            .file_with(&format!("clips/{directory}/intro.txt"), directory);
    }
    let clips = fixture.tree.join("clips");
    let job = TransferJob::new(
        Operation::Copy,
        [clips.clone()],
        &fixture.tree.join("to"),
        fixture.queue.config().transfer_options(),
    );
    let id = fixture.queue.submit(job.unwrap()).unwrap();
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    fixture.drive(cx, |window, cx| window.click(of_job(FILES, id), cx));
    let (mut sources, mut targets) = fixture.drive(cx, |window, _| {
        let column = |column| [0, 1].map(|row| cell(window, row, column).unwrap());
        (column(0), column(3))
    });
    sources.sort();
    targets.sort();
    let below = |directory: &str| ["monday", "tuesday"].map(|day| Path::new(directory).join(day).join("intro.txt"));
    assert_eq!(sources, below("").map(|path| path.display().to_string()));
    assert_eq!(targets, below("clips").map(|path| path.display().to_string()));

    // The tooltip has the whole path.
    fixture.drive(cx, |window, cx| window.hover(file_cell(0, 0), cx));
    let tooltip = tooltip(&fixture, cx).unwrap();
    assert!(tooltip.starts_with(&clips.display().to_string()), "{tooltip}");
}

#[gpui_kit::test]
async fn the_target_and_the_files_are_shown_in_the_file_manager(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let id = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    fixture.choose(cx, of_job(MENU, id), "Open the target folder");
    assert_eq!(*fixture.closing.opened.lock().unwrap(), [fixture.tree.join("to")]);

    fixture.drive(cx, |window, cx| window.click(of_job(FILES, id), cx));
    for label in [
        "Show the source in the file manager",
        "Show the target in the file manager",
    ] {
        fixture.drive(cx, |window, cx| window.right_click(file_cell(0, 0), cx));
        fixture.choose_entry(cx, label);
    }
    assert_eq!(
        *fixture.closing.revealed.lock().unwrap(),
        [fixture.tree.join("from/one.txt"), fixture.tree.join("to/one.txt")]
    );

    // A file that is gone is not shown, and the window says so.
    std::fs::remove_file(fixture.tree.join("to/one.txt")).unwrap();
    fixture.drive(cx, |window, cx| window.right_click(file_cell(0, 0), cx));
    fixture.choose_entry(cx, "Show the target in the file manager");
    assert_eq!(fixture.closing.revealed.lock().unwrap().len(), 2);
    let error = fixture.view.read_with(cx, |view, _| view.error.clone()).unwrap();
    assert!(error.starts_with("Failed to show "), "{error}");
}

#[gpui_kit::test]
async fn the_reason_of_a_failed_file_is_shown_and_copied(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.tree.dir("to/two.txt");
    let id = fixture.copy(&["one.txt", "two.txt"]);
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    fixture.drive(cx, |window, cx| window.click(of_job(FILES, id), cx));
    fixture.drive(cx, |window, cx| window.click(of_job(ONLY_PROBLEMS, id), cx));
    let problem = fixture.queue.problem_files(id).unwrap().remove(0);
    let JobFileState::Done(FileOutcome::Failed(reason)) = problem.state else {
        panic!("{:?}", problem.state);
    };

    fixture.drive(cx, |window, cx| window.hover(file_cell(0, 2), cx));
    assert_eq!(tooltip(&fixture, cx), Some(format!("Failed: {reason}")));

    fixture.drive(cx, |window, cx| window.click(of_job(COPY_PROBLEMS, id), cx));
    let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap();
    assert!(
        copied.starts_with(&format!("{}\tFailed\t", problem.source.display())),
        "{copied}"
    );
    assert_eq!(copied.lines().count(), 1);
}

#[gpui_kit::test]
async fn the_title_shows_the_progress_of_the_running_jobs(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt"]);
    let view = fixture.view.clone();
    fixture
        .wait_for(cx, move |_, cx| {
            view.read(cx).rows.iter().any(|row| row.fraction().is_some())
        })
        .await;
    let title = fixture.title(cx);
    assert!(title.starts_with("0%"), "{title}");
    gate.open();
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    assert_eq!(fixture.title(cx), "Filemove");
}

#[gpui_kit::test]
async fn settings_count_at_once_and_are_saved(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let settings = fixture.open_settings(cx).await;
    cx.update_window(settings, |_, window, cx| {
        // Everything is in view.
        window.resize(size(px(600.0), px(1200.0)));
        window.render_frame(cx);
        window.click(NEVER_ASK, cx);
        window.click((ElementId::from(MAX_JOBS), "more"), cx);
        window.click((limit_control(DriveType::Hdd, 2), "less"), cx);
        window.click(VERIFICATION, cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(settings, |_, window, cx| {
        // A menu opens with its checked item highlighted, "Compare the contents", followed by "Compare the size".
        window.press("down", cx);
        window.press("enter", cx);
        // "Automatic" comes first and is checked, and "SSD" is third.
        window.click((DRIVE_TYPE, 0_usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(settings, |_, window, cx| {
        for key in ["down", "down", "enter"] {
            window.press(key, cx);
        }
    })
    .unwrap();
    let config = fixture.queue.config();
    assert!(config.unattended);
    assert_eq!(config.verify, VerifyMode::Size);
    assert_eq!(config.max_jobs, NonZeroUsize::new(5));
    assert_eq!(config.drives, [("T:".to_string(), DriveType::Ssd)].into());
    assert_eq!(config.drive_config().limits(DriveType::Hdd).threads.get(), 3);

    let path = fixture.tree.join(CONFIG_FILE);
    fixture
        .wait_for(cx, move |_, _| {
            load_user_config_section_at::<FilemoveConfig>(&path, CONFIG_SECTION).is_ok_and(|saved| saved == *config)
        })
        .await;
    // A second click shows the same window.
    let windows = cx.update(|cx| cx.windows().len());
    fixture.drive(cx, |window, cx| window.click(SETTINGS, cx));
    assert_eq!(cx.update(|cx| cx.windows().len()), windows);
}

/// Make the close button quit.
fn quit_from_the_close_button(fixture: &Fixture) {
    fixture.queue.set_config(FilemoveConfig {
        close_button: CloseButton::Quit,
        ..fixture.queue.config().as_ref().clone()
    });
}

#[gpui_kit::test]
async fn the_close_button_minimizes_and_stops_nothing(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;
    fixture.close(cx);
    assert!(fixture.closing.was_minimized.get());
    assert!(!fixture.closing.has_quit.get());
    gate.open();
    fixture.wait_for_state(cx, id, JobState::Finished).await;
}

#[gpui_kit::test]
fn an_idle_app_quits_at_once(cx: &TestAppContext) {
    let fixture = Fixture::new(cx);
    quit_from_the_close_button(&fixture);
    fixture.close(cx);
    assert!(fixture.closing.has_quit.get());
    assert!(!fixture.closing.was_minimized.get());
}

#[gpui_kit::test]
fn the_shortcut_quits_also_when_the_close_button_minimizes(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.drive(cx, |window, cx| window.press(QUIT_KEYS, cx));
    assert!(fixture.closing.has_quit.get());
}

#[gpui_kit::test]
async fn quitting_during_a_transfer_asks_and_finishes_the_file(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_one_job_at_a_time(cx);
    quit_from_the_close_button(&fixture);
    let id = fixture.copy(&["one.txt", "two.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;
    let queue = fixture.queue.clone();
    fixture
        .wait_for(cx, move |_, _| queue.file_count(id).unwrap() == 1)
        .await;

    // "No" changes nothing.
    fixture.close(cx);
    fixture.drive(cx, |window, cx| {
        assert!(window.has_active_dialog(cx));
        window.press("escape", cx);
    });
    fixture.drive(cx, |window, cx| assert!(!window.has_active_dialog(cx)));
    assert_eq!(fixture.job(id).state, JobState::Running);
    assert!(!fixture.closing.has_quit.get());

    fixture.close(cx);
    fixture.drive(cx, |window, cx| window.click(CONFIRM, cx));
    fixture.drive(cx, |window, _| assert!(window.try_find(QUIT_NOW).is_some()));
    assert!(!fixture.closing.has_quit.get());
    gate.open();
    let closing = Rc::clone(&fixture.closing);
    fixture.wait_for(cx, move |_, _| closing.has_quit.get()).await;
    assert_eq!(
        fixture
            .tree
            .files()
            .iter()
            .filter(|file| file.starts_with("to/"))
            .count(),
        1
    );
    assert!(fixture.tree.exists("to/one.txt"));
    assert!(!fixture.job(id).state.is_final());
}

#[gpui_kit::test]
async fn quitting_now_leaves_no_partial_file(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;
    let queue = fixture.queue.clone();
    fixture
        .wait_for(cx, move |_, _| queue.file_count(id).unwrap() == 1)
        .await;
    fixture.drive(cx, |window, cx| window.press(QUIT_KEYS, cx));
    fixture.drive(cx, |window, cx| window.click(CONFIRM, cx));
    fixture.drive(cx, |window, cx| window.click(QUIT_NOW, cx));
    gate.open();
    let closing = Rc::clone(&fixture.closing);
    fixture.wait_for(cx, move |_, _| closing.has_quit.get()).await;
    let files = fixture.tree.files();
    assert!(files.iter().all(|file| !file.starts_with("to/")), "{files:?}");
    assert!(fixture.tree.exists("from/one.txt"));
}

#[gpui_kit::test]
async fn chosen_files_wait_for_their_target(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let files = ["one.txt", "two.txt"].map(|name| fixture.tree.file_with(&format!("from/{name}"), name));
    for file in [&files[0], &files[1], &files[0]] {
        let request = WindowRequest::Select(vec![file.clone()]);
        fixture.requests.try_send(request).unwrap();
    }
    cx.run_until_parked();
    fixture.drive(cx, |_, cx| assert_eq!(fixture.view.read(cx).selection, files));

    // Closing the dialog keeps the files.
    fixture.drive(cx, |window, cx| window.click(MOVE_SELECTION, cx));
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();
    assert_eq!(fixture.queue.jobs().len(), 0);

    fixture.drive(cx, |window, cx| window.click(MOVE_SELECTION, cx));
    let target = fixture.tree.dir("to");
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec![target])
    });
    cx.run_until_parked();
    let id = fixture.queue.jobs().first().unwrap().id;
    fixture.wait_for_state(cx, id, JobState::Finished).await;
    assert!(fixture.tree.exists("to/one.txt") && fixture.tree.exists("to/two.txt"));
    assert!(!fixture.tree.exists("from/one.txt"));
    fixture.drive(cx, |window, cx| {
        assert_eq!(fixture.view.read(cx).selection.len(), 0);
        assert!(window.try_find(COPY_SELECTION).is_none());
    });
}

#[gpui_kit::test]
fn dropped_files_wait_for_their_target(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    fixture.drive(cx, |window, cx| {
        window.render_frame(cx);
        let hint = window.find(EMPTY_HINT).label().map(ToString::to_string).unwrap();
        assert!(hint.contains("Drop files here"), "{hint}");
    });
    let files = ["one.txt", "two.txt"].map(|name| fixture.tree.file_with(&format!("from/{name}"), name));
    let position = point(px(200.0), px(200.0));
    let mut window = VisualTestContext::from_window(fixture.window, cx);
    window.simulate_event(FileDropEvent::Entered {
        position,
        paths: ExternalPaths(files.iter().cloned().collect()),
    });
    window.simulate_event(FileDropEvent::Pending { position });
    window.simulate_event(FileDropEvent::Submit { position });
    fixture.drive(cx, |window, cx| {
        assert_eq!(fixture.view.read(cx).selection, files);
        window.render_frame(cx);
        assert!(window.try_find(COPY_SELECTION).is_some());
    });
}

#[cfg(windows)]
#[gpui_kit::test]
async fn explorer_settings_go_to_the_registry(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx);
    let temporary = TemporaryExplorer::new("window");
    let explorer = temporary.integration.clone();
    fixture.view.update(cx, |view, _| {
        view.session.settings.explorer = Some(explorer.clone());
    });
    let settings = fixture.open_settings(cx).await;
    // A menu opens with its checked item highlighted, so the keys start from the current value.
    let choose = |cx: &mut TestAppContext, control: &'static str, keys: &[&str]| {
        cx.update_window(settings, |_, window, cx| {
            window.resize(size(px(600.0), px(1200.0)));
            window.render_frame(cx);
            window.click(control, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(settings, |_, window, cx| {
            for key in keys {
                window.press(key, cx);
            }
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    choose(cx, EXPLORER, &["down", "down"]);
    assert_eq!(explorer.scope(), ExplorerScope::Full);
    assert_eq!(temporary.bypass_key(), Some(BypassKey::ScrollLock.virtual_key()));
    choose(cx, BYPASS_KEY, &["down"]);
    assert_eq!(fixture.queue.config().bypass_key, BypassKey::CapsLock);
    assert_eq!(temporary.bypass_key(), Some(BypassKey::CapsLock.virtual_key()));
    choose(cx, EXPLORER, &["up", "up"]);
    assert_eq!(explorer.scope(), ExplorerScope::Off);
}
