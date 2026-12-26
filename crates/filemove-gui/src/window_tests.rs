//! Tests that drive the real window over a real queue.

#![expect(
    clippy::future_not_send,
    reason = "the test contexts of GPUI stay on their foreground thread"
)]

use cli_tools_filemove::{JobState, VerifyMode};
use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt as _;

use crate::control_ids::{JOB_ROW, PAUSE, REMOVE, RESUME, STOP, UNATTENDED, VERIFY, of_job};
use crate::test_helpers::Fixture;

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

    fixture.drive(cx, |window, cx| window.click(of_job(REMOVE, id), cx));
    assert_eq!(fixture.queue.jobs(), []);
    fixture.drive(cx, |window, _| assert!(window.try_find(of_job(JOB_ROW, id)).is_none()));
}

#[gpui_kit::test]
async fn the_options_of_a_running_job_can_be_changed(cx: &mut TestAppContext) {
    let (fixture, gate) = Fixture::with_gate(cx);
    let id = fixture.copy(&["one.txt"]);
    fixture.wait_for_state(cx, id, JobState::Running).await;
    fixture.drive(cx, |window, cx| {
        assert_eq!(window.find(of_job(VERIFY, id)).checked(), Some(true));
        window.click(of_job(VERIFY, id), cx);
        window.click(of_job(UNATTENDED, id), cx);
    });
    let options = fixture.job(id).options;
    assert_eq!((options.verify, options.unattended), (VerifyMode::None, true));
    fixture.drive(cx, |window, cx| {
        assert_eq!(window.find(of_job(VERIFY, id)).checked(), Some(false));
        window.click(of_job(VERIFY, id), cx);
    });
    assert_eq!(fixture.job(id).options.verify, VerifyMode::Hash);
    gate.open();
    fixture.wait_for_state(cx, id, JobState::Finished).await;
}
