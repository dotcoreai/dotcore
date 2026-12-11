//! Conversion of system times to the protobuf timestamp.
//!
//! Callers hand over a standard system time and get the message the generated bindings carry.
//! Times outside what the message can hold are clamped instead of failing.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::google::protobuf::Timestamp;

/// Converts a system time into a protobuf timestamp. Times before the Unix epoch become the
/// epoch itself, and seconds beyond the protobuf range saturate.
pub fn timestamp_from(time: SystemTime) -> Timestamp {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp {
        seconds: duration.as_secs().try_into().unwrap_or(i64::MAX),
        nanos: duration.subsec_nanos() as i32,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_time_after_the_epoch_keeps_its_exact_seconds_and_nanoseconds() {
        let time = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);

        assert_eq!(
            timestamp_from(time),
            Timestamp {
                seconds: 1_700_000_000,
                nanos: 123_456_789,
            }
        );
    }

    #[test]
    fn a_time_before_the_epoch_becomes_the_epoch() {
        let time = UNIX_EPOCH - Duration::new(5, 500_000_000);

        assert_eq!(
            timestamp_from(time),
            Timestamp {
                seconds: 0,
                nanos: 0
            }
        );
    }
}
