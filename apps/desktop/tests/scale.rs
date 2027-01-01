use gpui::{Bounds, point, px, size};
use sleep_desktop::scale::Scale;

#[test]
fn a_canvas_is_scaled_in_the_middle_of_its_room() {
    let scale = Scale::new(Bounds::new(point(px(10.0), px(20.0)), size(px(300.0), px(100.0))), (50.0, 50.0));
    assert_eq!(scale.there(0.0, 0.0), point(px(110.0), px(20.0)));
    assert_eq!(scale.there(50.0, 50.0), point(px(210.0), px(120.0)));
    assert_eq!(scale.back(point(px(160.0), px(70.0))), (25.0, 25.0));
}
