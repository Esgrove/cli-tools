//! Tests that drive the real window over a real queue.

#![expect(
    clippy::future_not_send,
    reason = "the test contexts of GPUI stay on their foreground thread"
)]

use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt as _;

use crate::control_ids::{JOB_ROW, of_job};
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
