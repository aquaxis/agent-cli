use super::*;

impl ScrollOverlay {
    /// An active overlay whose last draw and last spinner step are this old.
    pub(in crate::app) fn pretend_drawn(&mut self, draw: Duration, beat: Duration) {
        let now = std::time::Instant::now();
        self.active = true;
        self.last_draw = now - draw;
        self.last_beat = now - beat;
    }
}

#[test]
fn too_many_rows_are_counted_and_the_last_ones_stay() {
    let rows = |n: usize| (1..=n).map(|i| format!("r{i}")).collect::<Vec<_>>();
    assert_eq!(cap_rows(rows(3), 3), rows(3));
    assert_eq!(cap_rows(rows(5), 3), ["… +3 more", "r4", "r5"]);
    assert_eq!(cap_rows(rows(2), 0), ["… +2 more"]);
    assert!(cap_rows(Vec::new(), 0).is_empty());
}
