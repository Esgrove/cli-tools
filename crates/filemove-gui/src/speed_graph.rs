//! The speed history that is drawn behind a row, and the progress line along its bottom edge.

use gpui_kit::{
    App, Bounds, Hsla, IntoElement, PathBuilder, Pixels, Point, Styled as _, Window, canvas, fill, point, px, size,
};

use crate::job_row::{HISTORY_LENGTH, JobRow};
use crate::theme::{color, palette};

/// Opacity of the area under the speed.
const AREA_ALPHA: f32 = 0.16;

/// Opacity of the progress line of a job that does not run.
const IDLE_ALPHA: f32 = 0.4;

/// Part of the height that the highest speed reaches, which leaves room above it.
const GRAPH_HEIGHT: f32 = 0.9;

/// Height of the progress line.
const LINE_HEIGHT: Pixels = px(2.0);

/// What is drawn behind one row.
struct SpeedGraph {
    /// The height of each value from 0 to 1, from the oldest to the newest.
    levels: Vec<f32>,
    /// The part of the job that is done.
    fraction: f32,
    /// Color of the graph and the line.
    color: Hsla,
}

impl SpeedGraph {
    /// Draw into the bounds of the row.
    fn paint(&self, bounds: Bounds<Pixels>, window: &mut Window) {
        if self.levels.len() > 1 {
            let mut path = PathBuilder::fill();
            path.add_polygon(&self.area(bounds), true);
            if let Ok(path) = path.build() {
                window.paint_path(path, self.color.opacity(AREA_ALPHA));
            }
        }
        let line = Bounds::new(
            point(bounds.left(), bounds.bottom() - LINE_HEIGHT),
            size(bounds.size.width * self.fraction, LINE_HEIGHT),
        );
        window.paint_quad(fill(line, self.color));
    }

    /// The corners of the area under the speed, with the newest value at the right edge.
    fn area(&self, bounds: Bounds<Pixels>) -> Vec<Point<Pixels>> {
        let step = bounds.size.width / (HISTORY_LENGTH - 1) as f32;
        let left = bounds.right() - step * self.levels.len().saturating_sub(1) as f32;
        let tops = self.levels.iter().enumerate().map(|(place, level)| {
            point(
                left + step * place as f32,
                bounds.bottom() - bounds.size.height * (GRAPH_HEIGHT * level),
            )
        });
        std::iter::once(point(left, bounds.bottom()))
            .chain(tops)
            .chain(std::iter::once(point(bounds.right(), bounds.bottom())))
            .collect()
    }
}

/// The background of a row. It covers its parent, which has to be positioned.
pub fn speed_graph(row: &JobRow, cx: &App) -> impl IntoElement + use<> {
    let palette = palette(cx);
    let base = if row.status.progress.files_failed > 0 {
        palette.warning
    } else {
        palette.accent
    };
    let graph = SpeedGraph {
        levels: levels(row.history.speeds()),
        fraction: row.fraction().unwrap_or_default(),
        color: color(base).opacity(if row.speed().is_some() { 1.0 } else { IDLE_ALPHA }),
    };
    canvas(|_, _, _| (), move |bounds, (), window, _| graph.paint(bounds, window))
        .absolute()
        .top_0()
        .left_0()
        .size_full()
}

/// The height of each speed compared with the highest one, from 0 to 1.
fn levels(speeds: impl ExactSizeIterator<Item = u64>) -> Vec<f32> {
    let speeds: Vec<u64> = speeds.collect();
    let highest = speeds.iter().copied().max().unwrap_or_default().max(1);
    speeds
        .into_iter()
        .map(|speed| (speed as f64 / highest as f64) as f32)
        .collect()
}

#[cfg(test)]
mod test_speed_graph {
    use super::*;

    fn graph(levels: Vec<f32>) -> SpeedGraph {
        SpeedGraph {
            levels,
            fraction: 0.5,
            color: Hsla::default(),
        }
    }

    #[test]
    fn levels_are_relative_to_the_highest_speed() {
        assert_eq!(levels([50, 200, 0].into_iter()), [0.25, 1.0, 0.0]);
        assert_eq!(levels([0, 0].into_iter()), [0.0, 0.0]);
        assert_eq!(levels([].into_iter()), [0.0; 0]);
    }

    #[test]
    fn the_newest_value_is_at_the_right_edge() {
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(478.0), px(100.0)));
        let corners = graph(vec![1.0, 0.5, 0.5]).area(bounds);
        let expected = [
            (484.0, 120.0),
            (484.0, 30.0),
            (486.0, 75.0),
            (488.0, 75.0),
            (488.0, 120.0),
        ];
        assert_eq!(corners, expected.map(|(left, top)| point(px(left), px(top))));
    }
}
