//! `AV2_QUEUE_PUBLISH_MS`: the queue copy's refresh window.
#![cfg(feature = "api")]
use av2_server::api::{PUBLISH_EVERY, publish_every_from};
use std::time::Duration;

#[test]
fn unset_or_bad_values_keep_the_one_second_window() {
    assert_eq!(publish_every_from(None), PUBLISH_EVERY);
    assert_eq!(publish_every_from(Some("")), PUBLISH_EVERY);
    assert_eq!(publish_every_from(Some("fast")), PUBLISH_EVERY);
    assert_eq!(publish_every_from(Some("50")), PUBLISH_EVERY);
}

#[test]
fn a_value_in_milliseconds_sets_the_window() {
    assert_eq!(publish_every_from(Some("5000")), Duration::from_secs(5));
    assert_eq!(publish_every_from(Some(" 250 ")), Duration::from_millis(250));
}
