//! The camera's own clock, from the RTCP sender reports beside its video
//! (RFC 3550 section 6.4.1).

use falcon_core::CameraMeter;
use jiff::{SignedDuration, Timestamp};
use retina::rtcp::{ReceivedCompoundPacket, TypedPacketRef};

/// Seconds from the NTP epoch, 1900, to the Unix epoch.
const NTP_TO_UNIX_SECS: i64 = 2_208_988_800;
/// A clock further off than this was never set, or counts from when the
/// camera started, which the RFC allows. It says nothing of the time.
const NO_CLOCK: SignedDuration = SignedDuration::from_hours(24 * 365);

/// Tell the meter how far the camera's clock is from this server's, when a
/// packet of its video's stream says.
pub(super) fn report(meter: Option<&CameraMeter>, packet: &ReceivedCompoundPacket) {
    let Some(meter) = meter else { return };
    for part in packet.pkts() {
        if let Ok(Some(TypedPacketRef::SenderReport(report))) = part.as_typed() {
            meter.camera_clock(ahead(report.ntp_timestamp().0, Timestamp::now()));
        }
    }
}

/// How far `ntp`, in 2^-32 seconds, is ahead of `now`: negative behind,
/// `None` for no clock.
fn ahead(ntp: u64, now: Timestamp) -> Option<SignedDuration> {
    // The seconds wrap in 2036: of the two that `ntp` can mean, the one
    // nearer to now.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    let seconds = ((ntp >> 32) as u32)
        .wrapping_sub((now.as_second() + NTP_TO_UNIX_SECS) as u32)
        .cast_signed();
    let nanos = (((ntp & 0xffff_ffff) * 1_000_000_000) >> 32).cast_signed();
    let ahead = SignedDuration::from_secs(seconds.into()) + SignedDuration::from_nanos(nanos)
        - SignedDuration::from_nanos(now.subsec_nanosecond().into());
    (ahead.abs() <= NO_CLOCK).then_some(ahead)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn ntp(at: Timestamp) -> u64 {
        let seconds = (at.as_second() + NTP_TO_UNIX_SECS).rem_euclid(1 << 32);
        let fraction = (i64::from(at.subsec_nanosecond()) << 32) / 1_000_000_000;
        (seconds.cast_unsigned() << 32) | fraction.cast_unsigned()
    }

    proptest! {
        /// Whatever the date, also as the seconds wrap in 2036.
        #[test]
        fn a_clock_reads_as_far_off_as_it_is(
            now_ms in 1_600_000_000_000i64..4_000_000_000_000,
            off_ms in -31_000_000_000i64..31_000_000_000,
        ) {
            let now = Timestamp::from_millisecond(now_ms).unwrap();
            let off = SignedDuration::from_millis(off_ms);
            let read = ahead(ntp(now + off), now).unwrap();
            prop_assert!((read - off).abs() < SignedDuration::from_micros(1), "{read:?}");
        }
    }

    #[test]
    fn a_clock_never_set_is_no_clock() {
        let now: Timestamp = "2026-12-27T12:00:00Z".parse().unwrap();
        let unset = ["1970-01-01T00:10:00Z", "2000-01-01T00:10:00Z"];
        for camera in unset.map(|t| t.parse::<Timestamp>().unwrap()) {
            assert_eq!(ahead(ntp(camera), now), None, "{camera}");
        }
        // An hour since it started, and nothing at all.
        assert_eq!(ahead(3_600 << 32, now), None);
        assert_eq!(ahead(0, now), None);
    }
}
