use super::swap_buffers_from;

#[test]
fn defaults_to_double_and_clamps_range() {
    assert_eq!(swap_buffers_from(None), 2);
    assert_eq!(swap_buffers_from(Some("")), 2);
    assert_eq!(swap_buffers_from(Some("invalid")), 2);
    assert_eq!(swap_buffers_from(Some("2")), 2);
    assert_eq!(swap_buffers_from(Some(" 3 ")), 3);
    assert_eq!(swap_buffers_from(Some("4")), 4);
    assert_eq!(swap_buffers_from(Some("1")), 2);
    assert_eq!(swap_buffers_from(Some("8")), 4);
}
