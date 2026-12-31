// The fixture has no Report ID prefix. Require all six key slots.
pub fn matches_input(input: u16, handle: u16, key: u8, value: &[u8]) -> bool {
    handle == input && value == [0, 0, key, 0, 0, 0, 0, 0]
}

#[test]
fn validate_report_handle_length_and_release() {
    let press = [0, 0, 4, 0, 0, 0, 0, 0];
    assert!(matches_input(9, 9, 4, &press));
    assert!(matches_input(9, 9, 0, &[0; 8]));
    assert!(!matches_input(9, 12, 4, &press));
    assert!(!matches_input(9, 9, 0, &press));
    assert!(!matches_input(9, 9, 4, &press[..7]));
    assert!(!matches_input(9, 9, 0, &[0; 9]));
    assert!(!matches_input(9, 9, 4, &[0, 0, 4, 5, 0, 0, 0, 0]));
}
