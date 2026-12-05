use super::*;
#[test]
fn resolves_app_paths_within_the_discovered_origin_and_base_directory() {
    let base = "https://apps.example.org/team/shop";
    assert_eq!(
        target(base, "/ready?format=json").unwrap().as_str(),
        "https://apps.example.org/team/shop/ready?format=json"
    );
    assert!(target(base, "https://other.example.org/ready").is_err());
    assert!(target(base, "https://apps.example.org/team/other/").is_err());
    assert!(target(base, "../other").is_err());
}
#[test]
fn masks_cookie_values_preserving_attributes_and_repeated_headers() {
    assert_eq!(
        cookie_output("session=secret; Path=/; HttpOnly", false),
        "session=<redacted>; Path=/; HttpOnly"
    );
    assert_eq!(cookie_output("session=secret", true), "session=secret");
    assert!(headers(&["Authorization: Bearer caller".to_owned()]).is_err());
}
